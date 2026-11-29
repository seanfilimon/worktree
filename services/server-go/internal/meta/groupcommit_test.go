package meta

import (
	"context"
	"errors"
	"fmt"
	"path/filepath"
	"sync"
	"sync/atomic"
	"testing"

	bolt "go.etcd.io/bbolt"

	"github.com/seanfilimon/worktree/services/server-go/internal/domain"
)

func openGroupBolt(t *testing.T) *Bolt {
	t.Helper()
	b, err := NewBolt(filepath.Join(t.TempDir(), "meta.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = b.Close() })
	return b
}

type gcDoc struct {
	N int `json:"n"`
}

// Writers that arrive during a commit share the next transaction, and
// every one of them is durable when its call returns.
func TestGroupCommitCoalescesConcurrentWriters(t *testing.T) {
	b := openGroupBolt(t)
	ctx := context.Background()

	// Hold the first transaction open until the others are queued.
	const writers = 40
	entered, release := make(chan struct{}), make(chan struct{})
	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		err := b.update(ctx, func(tx *bolt.Tx) error {
			select {
			case <-entered:
			default:
				close(entered)
			}
			<-release
			return nil
		})
		if err != nil {
			t.Error(err)
		}
	}()
	<-entered
	before := b.WriteTransactions()
	for i := range writers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if err := b.PutDoc(ctx, "gc", fmt.Sprintf("k%03d", i), gcDoc{N: i}); err != nil {
				t.Error(err)
			}
		}()
	}
	// Wait until all of them are queued behind the open transaction.
	for {
		b.group.mu.Lock()
		n := len(b.group.queue)
		b.group.mu.Unlock()
		if n == writers {
			break
		}
	}
	close(release)
	wg.Wait()

	if got := b.WriteTransactions() - before; got != 1 {
		t.Fatalf("%d writers used %d transactions, want 1", writers, got)
	}
	raws, err := b.ListDocs(ctx, "gc", "")
	if err != nil || len(raws) != writers {
		t.Fatalf("stored %d docs (%v), want %d", len(raws), err, writers)
	}
}

// A failing writer gets its own error and loses only its own writes, even
// the ones it made before failing.
func TestGroupCommitIsolatesFailures(t *testing.T) {
	b := openGroupBolt(t)
	ctx := context.Background()
	boom := errors.New("boom")

	entered, release := make(chan struct{}), make(chan struct{})
	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		_ = b.update(ctx, func(tx *bolt.Tx) error {
			close(entered)
			<-release
			return nil
		})
	}()
	<-entered

	const writers = 30
	var failedRuns atomic.Int32
	errs := make([]error, writers)
	for i := range writers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if i%3 == 1 {
				errs[i] = b.Atomic(ctx, func(ctx context.Context) error {
					failedRuns.Add(1)
					if err := b.PutDoc(ctx, "gc", fmt.Sprintf("partial%03d", i), gcDoc{}); err != nil {
						return err
					}
					return boom
				})
				return
			}
			errs[i] = b.PutDoc(ctx, "gc", fmt.Sprintf("k%03d", i), gcDoc{N: i})
		}()
	}
	for {
		b.group.mu.Lock()
		n := len(b.group.queue)
		b.group.mu.Unlock()
		if n == writers {
			break
		}
	}
	close(release)
	wg.Wait()

	want := 0
	for i, err := range errs {
		if i%3 == 1 {
			if !errors.Is(err, boom) {
				t.Fatalf("writer %d: %v, want boom", i, err)
			}
			continue
		}
		want++
		if err != nil {
			t.Fatalf("writer %d: %v", i, err)
		}
	}
	// Only the successful writers left documents: the partial writes of
	// the failed ones were rolled back.
	raws, err := b.ListDocs(ctx, "gc", "")
	if err != nil || len(raws) != want {
		t.Fatalf("%d docs stored (%v), want %d", len(raws), err, want)
	}
	if failedRuns.Load() < writers/3 {
		t.Fatalf("failing writers ran %d times", failedRuns.Load())
	}
}

// A panic surfaces on the goroutine of the writer that caused it and does
// not take the others with it.
func TestGroupCommitPanicStaysWithItsCaller(t *testing.T) {
	b := openGroupBolt(t)
	ctx := context.Background()

	entered, release := make(chan struct{}), make(chan struct{})
	var wg sync.WaitGroup
	wg.Add(3)
	go func() {
		defer wg.Done()
		_ = b.update(ctx, func(tx *bolt.Tx) error {
			close(entered)
			<-release
			return nil
		})
	}()
	<-entered
	var recovered any
	go func() {
		defer wg.Done()
		defer func() { recovered = recover() }()
		_ = b.update(ctx, func(tx *bolt.Tx) error { panic("kaboom") })
	}()
	var putErr error
	go func() {
		defer wg.Done()
		putErr = b.PutDoc(ctx, "gc", "ok", gcDoc{N: 1})
	}()
	for {
		b.group.mu.Lock()
		n := len(b.group.queue)
		b.group.mu.Unlock()
		if n == 2 {
			break
		}
	}
	close(release)
	wg.Wait()
	if recovered != "kaboom" {
		t.Fatalf("recovered %v, want the panic value", recovered)
	}
	var d gcDoc
	if putErr != nil || b.GetDoc(ctx, "gc", "ok", &d) != nil || d.N != 1 {
		t.Fatalf("the other writer lost its write: %v", putErr)
	}
}

// NextSeq hands out every number exactly once under contention (its
// function is repeated when a batch is rolled back).
func TestGroupCommitSequencesStayUnique(t *testing.T) {
	b := openGroupBolt(t)
	ctx := context.Background()
	const n = 200
	seen := make([]atomic.Bool, n+1)
	var wg sync.WaitGroup
	for i := range n {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if i%7 == 0 {
				// A failing neighbour forces rollbacks.
				_ = b.CreateDoc(ctx, "gc", "dup", gcDoc{})
			}
			v, err := b.NextSeq(ctx, "s")
			if err != nil || v < 1 || v > n {
				t.Errorf("NextSeq = %d, %v", v, err)
				return
			}
			if seen[v].Swap(true) {
				t.Errorf("sequence value %d handed out twice", v)
			}
		}()
	}
	wg.Wait()
}

func TestAtomicCommitsTogetherOrNotAtAll(t *testing.T) {
	b := openGroupBolt(t)
	ctx := context.Background()

	before := b.WriteTransactions()
	err := b.Atomic(ctx, func(ctx context.Context) error {
		if err := b.PutDoc(ctx, "at", "a", gcDoc{N: 1}); err != nil {
			return err
		}
		// Reads inside the transaction see its writes.
		var d gcDoc
		if err := b.GetDoc(ctx, "at", "a", &d); err != nil || d.N != 1 {
			return fmt.Errorf("read inside the transaction: %+v %v", d, err)
		}
		if _, err := b.NextSeq(ctx, "at"); err != nil {
			return err
		}
		return b.AppendAudit(ctx, &domain.AuditEvent{ID: "e1", Action: "x"})
	})
	if err != nil {
		t.Fatal(err)
	}
	if got := b.WriteTransactions() - before; got != 1 {
		t.Fatalf("Atomic used %d transactions, want 1", got)
	}

	boom := errors.New("boom")
	err = b.Atomic(ctx, func(ctx context.Context) error {
		if err := b.PutDoc(ctx, "at", "b", gcDoc{N: 2}); err != nil {
			return err
		}
		return boom
	})
	if !errors.Is(err, boom) {
		t.Fatalf("Atomic = %v, want boom", err)
	}
	var d gcDoc
	if err := b.GetDoc(ctx, "at", "b", &d); !errors.Is(err, domain.ErrNotFound) {
		t.Fatalf("a rolled back write is visible: %v", err)
	}
	if err := b.GetDoc(ctx, "at", "a", &d); err != nil {
		t.Fatalf("the committed write is gone: %v", err)
	}
}

// An operation that fails inside the transaction abandons all of it, even
// when the caller ignores the error.
func TestAtomicAbandonsOnIgnoredError(t *testing.T) {
	b := openGroupBolt(t)
	ctx := context.Background()
	if err := b.PutDoc(ctx, "at", "taken", gcDoc{}); err != nil {
		t.Fatal(err)
	}
	err := b.Atomic(ctx, func(ctx context.Context) error {
		if err := b.PutDoc(ctx, "at", "x", gcDoc{N: 1}); err != nil {
			return err
		}
		_ = b.CreateDoc(ctx, "at", "taken", gcDoc{}) // fails, ignored
		return nil
	})
	if !errors.Is(err, domain.ErrAlreadyExists) {
		t.Fatalf("Atomic = %v, want the ignored error", err)
	}
	var d gcDoc
	if err := b.GetDoc(ctx, "at", "x", &d); !errors.Is(err, domain.ErrNotFound) {
		t.Fatalf("the transaction was not abandoned: %v", err)
	}
}

func TestAtomicNestingAndLateContext(t *testing.T) {
	b := openGroupBolt(t)
	ctx := context.Background()
	var inner context.Context
	before := b.WriteTransactions()
	err := b.Atomic(ctx, func(ctx context.Context) error {
		inner = ctx
		return b.Atomic(ctx, func(ctx context.Context) error {
			return b.PutDoc(ctx, "at", "n", gcDoc{N: 1})
		})
	})
	if err != nil || b.WriteTransactions()-before != 1 {
		t.Fatalf("nested Atomic: %v, %d transactions", err, b.WriteTransactions()-before)
	}
	// A context that outlives its transaction behaves like a plain one.
	if err := b.PutDoc(inner, "at", "late", gcDoc{N: 2}); err != nil {
		t.Fatal(err)
	}
	var d gcDoc
	if err := b.GetDoc(ctx, "at", "late", &d); err != nil || d.N != 2 {
		t.Fatalf("late write: %+v %v", d, err)
	}

	// Stores without transactions say so and do not run the function.
	ran := false
	err = Atomic(ctx, NewMemory(), func(context.Context) error { ran = true; return nil })
	if !errors.Is(err, ErrNotAtomic) || ran {
		t.Fatalf("Atomic on Memory = %v (ran %v)", err, ran)
	}
	if err := Atomic(ctx, b, func(ctx context.Context) error { return b.PutDoc(ctx, "at", "via", gcDoc{}) }); err != nil {
		t.Fatal(err)
	}
}
