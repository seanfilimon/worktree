package syncsvc

import (
	"context"
	"errors"

	"github.com/seanfilimon/worktree/services/server-go/internal/domain"
	"github.com/seanfilimon/worktree/services/server-go/internal/meta"
	"github.com/seanfilimon/worktree/services/server-go/internal/proto/syncpb"
)

// errTipMoved is returned by commitPush when the branch tip changed since
// the push was checked against it; nothing of the push was recorded
// beyond, on stores without transactions, its snapshot records.
var errTipMoved = errors.New("syncsvc: the branch tip moved")

// pushOpRef names the idempotency record of a push with an operation id.
// stored is set once the accepted response has been written.
type pushOpRef struct {
	treeID, opID, branch string
	stored               bool
}

// pushCommit is what an accepted push writes to the metadata store.
type pushCommit struct {
	p              *domain.Principal
	t              *domain.Tree
	branch         string
	oldTip, newTip string
	snaps          []*domain.Snapshot
	st             *pushState
	// details are those of the branch.push audit record.
	details map[string]string
	// op is nil for a push without an operation id.
	op *pushOpRef
}

// commitPush stores the snapshot records, moves the branch tip from
// c.oldTip to c.newTip and records the push: server reflog, audit records
// and, for a push with an operation id, the response a retry will get.
//
// With a transactional store all of it is one transaction: one commit
// (and one pair of fsyncs) instead of one per record, and a crash can no
// longer leave a moved branch without its reflog entry and audit record.
// If that transaction fails for any reason other than a moved tip, or the
// store has no transactions, the records are written one by one as before,
// which reports each failure precisely.
func (s *Service) commitPush(ctx context.Context, c *pushCommit) error {
	moved := false
	err := meta.Atomic(ctx, s.d.Store, func(ctx context.Context) error {
		moved = false
		err := s.writePush(ctx, c, true)
		moved = errors.Is(err, errTipMoved)
		return err
	})
	switch {
	case err == nil:
		return nil
	case moved:
		return errTipMoved
	case !errors.Is(err, meta.ErrNotAtomic):
		s.log.DebugContext(ctx, "push: single-transaction commit failed, writing records one by one", "tree", c.t.ID, "branch", c.branch, "err", err)
	}
	return s.writePush(ctx, c, false)
}

// writePush performs the writes of commitPush with ctx. inTx is set when
// ctx carries a transaction: errors are then returned as they are, since
// the caller rolls back and starts over outside the transaction.
func (s *Service) writePush(ctx context.Context, c *pushCommit, inTx bool) error {
	if c.op != nil {
		c.op.stored = false
	}
	// One store call for all snapshots when the store can (a push of N
	// snapshots otherwise commits N times outside a transaction). Any
	// refusal falls back to one at a time, which reports the exact
	// conflict.
	batched := false
	if bs, ok := s.d.Store.(snapshotBatchStore); ok && (inTx || len(c.snaps) > 1) {
		err := bs.PutSnapshots(ctx, c.snaps)
		if err != nil && inTx {
			return err
		}
		batched = err == nil
	}
	if !batched {
		for _, snap := range c.snaps {
			if inTx {
				if err := s.d.Store.PutSnapshot(ctx, snap); err != nil {
					return err
				}
			} else if err := s.putSnapshot(ctx, snap); err != nil {
				return err
			}
		}
	}
	if err := s.d.Store.CompareAndSwapBranchTip(ctx, c.t.ID, c.branch, c.oldTip, c.newTip); err != nil {
		if errors.Is(err, domain.ErrConflict) {
			return errTipMoved
		}
		if inTx {
			return err
		}
		return s.toStatus(ctx, err, "update branch")
	}
	s.recordPush(ctx, c)
	s.audit(ctx, c.p, domain.AuditEvent{
		TenantID:     c.t.TenantID,
		Action:       "branch.push",
		ResourceType: "branch",
		ResourceID:   c.t.ID + "/" + c.branch,
		Details:      c.details,
	})
	if c.op != nil {
		resp := &syncpb.PushResponse{Accepted: true, NewTip: snapshotIDToPB(c.newTip)}
		s.storePushOp(ctx, c.p, c.op.treeID, c.op.opID, c.op.branch, resp)
		c.op.stored = true
	}
	return nil
}
