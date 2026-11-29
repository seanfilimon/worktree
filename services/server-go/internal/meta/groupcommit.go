package meta

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"sync/atomic"

	bolt "go.etcd.io/bbolt"

	"github.com/seanfilimon/worktree/services/server-go/internal/opsmetrics"
)

// Group commit and caller-scoped transactions.
//
// A bbolt write transaction ends with two fsyncs (data, then meta page),
// which is nearly all of its cost: a few milliseconds each, and a full
// drive flush on macOS. Two mechanisms keep the number of commits down
// without acknowledging anything that is not durable:
//
//   - groupCommitter: writers that arrive while another commit is in
//     flight are queued and then run together in the next transaction, so
//     N concurrent writers pay for about one commit. A writer that finds
//     the store idle commits at once; nothing waits on a timer.
//
//   - Bolt.Atomic: a caller runs several store operations in one
//     transaction by passing down the context Atomic gives it.
//
// Both rely on the same rule: the function of a write transaction may run
// more than once (its first run is rolled back when another member of the
// batch fails), so it must not have effects outside the transaction that
// cannot be repeated. Assigning results to captured variables is fine;
// appending to them or counting in them is not.

// maxGroup bounds the writers of one transaction, so that a failure does
// not roll back and repeat an unbounded amount of work.
const maxGroup = 128

// errRunAlone tells a queued writer to run its function in a transaction
// of its own (it failed inside a shared one, or panicked).
var errRunAlone = errors.New("meta: run alone")

type groupCall struct {
	fn   func(tx *bolt.Tx) error
	done chan error
}

type groupCommitter struct {
	db *bolt.DB

	mu      sync.Mutex
	queue   []*groupCall
	running bool

	// commits counts the write transactions started.
	commits atomic.Uint64
}

// update runs fn in a write transaction, possibly shared with other
// callers, and returns once that transaction is committed (or fn failed).
func (g *groupCommitter) update(fn func(tx *bolt.Tx) error) error {
	opsmetrics.MetaWrites.Inc("")
	c := &groupCall{fn: fn, done: make(chan error, 1)}
	g.mu.Lock()
	g.queue = append(g.queue, c)
	lead := !g.running
	if lead {
		g.running = true
	}
	g.mu.Unlock()
	if lead {
		// Commit one batch here (it contains c), then hand the queue to a
		// goroutine so this caller is not held up by later arrivals.
		if g.drainOnce() {
			go func() {
				for g.drainOnce() {
				}
			}()
		}
	}
	err := <-c.done
	if errors.Is(err, errRunAlone) {
		g.started()
		return g.db.Update(fn)
	}
	return err
}

func (g *groupCommitter) started() {
	g.commits.Add(1)
	opsmetrics.MetaWriteTransactions.Inc("")
}

// drainOnce commits the next batch of queued writers and reports whether
// more are waiting; when none are, it marks the committer idle.
func (g *groupCommitter) drainOnce() bool {
	g.mu.Lock()
	n := min(len(g.queue), maxGroup)
	if n == 0 {
		g.running = false
		g.mu.Unlock()
		return false
	}
	batch := make([]*groupCall, n)
	copy(batch, g.queue)
	g.queue = append(g.queue[:0], g.queue[n:]...)
	g.mu.Unlock()

	g.commit(batch)

	g.mu.Lock()
	defer g.mu.Unlock()
	if len(g.queue) == 0 {
		g.running = false
		return false
	}
	return true
}

// commit runs the batch in one transaction. When a member fails, the
// transaction is rolled back, that member is taken out and the rest is
// tried again, so a failing writer never costs another one its write.
func (g *groupCommitter) commit(batch []*groupCall) {
	for len(batch) > 0 {
		failed, panicked := -1, false
		g.started()
		err := g.db.Update(func(tx *bolt.Tx) error {
			for i, c := range batch {
				if err := callTx(c.fn, tx, &panicked); err != nil {
					failed = i
					return err
				}
			}
			return nil
		})
		if failed < 0 {
			// Committed, or the commit itself failed: the same answer for
			// every member.
			for _, c := range batch {
				c.done <- err
			}
			return
		}
		c := batch[failed]
		if failed == 0 && !panicked {
			// It ran first, against exactly the state a transaction of its
			// own would have seen: its error stands.
			c.done <- err
		} else {
			// It saw uncommitted writes of earlier members (or panicked,
			// which must surface on its caller's goroutine).
			c.done <- errRunAlone
		}
		batch = append(batch[:failed:failed], batch[failed+1:]...)
	}
}

func callTx(fn func(tx *bolt.Tx) error, tx *bolt.Tx, panicked *bool) (err error) {
	defer func() {
		if r := recover(); r != nil {
			*panicked = true
			err = fmt.Errorf("meta: panic in transaction: %v", r)
		}
	}()
	return fn(tx)
}

// ---- caller-scoped transactions ---------------------------------------

type txScopeKey struct{}

// txScope is the open write transaction of a Bolt.Atomic call, carried in
// the context handed to its function.
type txScope struct {
	b      *Bolt
	tx     *bolt.Tx
	closed atomic.Bool
	// err is the first error of an operation that ran inside the scope.
	// Such an operation may have written before it failed, and its caller
	// may have ignored the error, so the whole transaction is abandoned.
	err error
}

func (b *Bolt) scope(ctx context.Context) *txScope {
	sc, _ := ctx.Value(txScopeKey{}).(*txScope)
	if sc == nil || sc.b != b || sc.closed.Load() {
		return nil
	}
	return sc
}

// run executes one store operation inside the scope's transaction.
func (sc *txScope) run(fn func(tx *bolt.Tx) error) error {
	err := fn(sc.tx)
	if err != nil && sc.err == nil {
		sc.err = err
	}
	return err
}

// Atomic runs fn with a context under which every operation on this store
// (reads and writes) uses one write transaction, committed when fn returns
// nil and rolled back otherwise: all of the writes become durable together
// or none does.
//
// The transaction is also abandoned, and the error returned, when any
// operation inside it failed, even if fn ignored that error: the failed
// operation may have written part of its changes.
//
// fn holds the store's only write lock. It must only do store operations
// with the context it is given, on its own goroutine: no I/O, no locks
// that other writers hold while they call the store, no store calls with
// another context (they would wait for this transaction forever). fn may
// run more than once (see the top of this file).
func (b *Bolt) Atomic(ctx context.Context, fn func(ctx context.Context) error) error {
	if b.scope(ctx) != nil {
		return fn(ctx)
	}
	return b.update(ctx, func(tx *bolt.Tx) error {
		sc := &txScope{b: b, tx: tx}
		defer sc.closed.Store(true)
		if err := fn(context.WithValue(ctx, txScopeKey{}, sc)); err != nil {
			return err
		}
		return sc.err
	})
}

// WriteTransactions returns how many write transactions the store has
// started since it was opened. Concurrent writers share transactions, so
// this grows more slowly than the number of write operations.
func (b *Bolt) WriteTransactions() uint64 { return b.group.commits.Load() }

// ErrNotAtomic is returned by Atomic (the function) for stores that cannot
// group operations into one transaction.
var ErrNotAtomic = errors.New("meta: store has no atomic transactions")

// Atomic runs fn in one transaction of store (see Bolt.Atomic). For a
// store without that ability it returns ErrNotAtomic without calling fn.
func Atomic(ctx context.Context, store any, fn func(ctx context.Context) error) error {
	a, ok := store.(interface {
		Atomic(ctx context.Context, fn func(ctx context.Context) error) error
	})
	if !ok {
		return ErrNotAtomic
	}
	return a.Atomic(ctx, fn)
}
