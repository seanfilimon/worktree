package syncsvc

import (
	"context"
	"errors"
	"path/filepath"
	"sync"
	"testing"

	"github.com/seanfilimon/worktree/services/server-go/internal/audit"
	"github.com/seanfilimon/worktree/services/server-go/internal/authz"
	"github.com/seanfilimon/worktree/services/server-go/internal/domain"
	"github.com/seanfilimon/worktree/services/server-go/internal/hash"
	"github.com/seanfilimon/worktree/services/server-go/internal/iam"
	"github.com/seanfilimon/worktree/services/server-go/internal/meta"
	"github.com/seanfilimon/worktree/services/server-go/internal/objstore"
)

// boltPushFixture is a Service on the production metadata store (bbolt)
// with the real audit log, so a push runs its single-transaction commit.
type boltPushFixture struct {
	t       *testing.T
	ctx     context.Context
	store   *meta.Bolt
	objects *objstore.DiskStore
	svc     *Service
	tree    *domain.Tree
	dave    *domain.Principal
}

func newBoltPushFixture(t *testing.T) *boltPushFixture {
	t.Helper()
	ctx := context.Background()
	store, err := meta.NewBolt(filepath.Join(t.TempDir(), "meta.db"))
	must(t, err)
	t.Cleanup(func() { _ = store.Close() })
	hist := meta.NewHistory(store)
	az := authz.New(store, authz.Options{})
	f := &boltPushFixture{t: t, ctx: ctx, store: store, objects: objstore.New(t.TempDir())}
	f.svc = New(Deps{Store: store, Objects: f.objects, History: hist, Authz: az, Bus: &fakeBus{}, Audit: audit.New(store, nil)})
	acme := &domain.Tenant{ID: "t-acme", Slug: "acme", Kind: domain.TenantOrg}
	must(t, store.CreateTenant(ctx, acme))
	acct := &domain.Account{ID: "a-dave", Username: "dave", TenantID: "t-dave"}
	must(t, store.CreateAccount(ctx, acct))
	must(t, store.PutMembership(ctx, &domain.Membership{TenantID: acme.ID, AccountID: acct.ID, Role: domain.RoleDeveloper}))
	f.dave = &domain.Principal{AccountID: acct.ID, Username: "dave", TenantID: acct.TenantID}
	f.tree = &domain.Tree{ID: "tree-web", TenantID: acme.ID, Name: "web", DefaultBranch: "main", Visibility: domain.VisibilityPrivate}
	must(t, store.CreateTree(ctx, f.tree))
	return f
}

func (f *boltPushFixture) commit(files map[string]string, parents ...commit) commit {
	f.t.Helper()
	c := makeCommit(f.tree.ID, files, parents...)
	for _, o := range c.objects {
		must(f.t, f.objects.Put(f.ctx, hash.Hash(o.GetHash().GetValue()), o.GetData()))
	}
	return c
}

func (f *boltPushFixture) tip(branch string) string {
	b, err := f.store.GetBranch(f.ctx, f.tree.ID, branch)
	if err != nil {
		return ""
	}
	return b.Tip
}

func (f *boltPushFixture) pushAudits() int {
	evs, err := f.store.ListAudit(f.ctx, domain.AuditFilter{Action: "branch.push", Limit: 1000})
	must(f.t, err)
	return len(evs)
}

// An accepted push writes its snapshot records, the branch move, the
// reflog entry, the audit record and the idempotency record in one
// metadata transaction.
func TestPushCommitsInOneTransaction(t *testing.T) {
	f := newBoltPushFixture(t)
	ctx := iam.WithPrincipal(f.ctx, f.dave)
	c1 := f.commit(map[string]string{"a.txt": "1"})
	c2 := f.commit(map[string]string{"a.txt": "2"}, c1)
	req := pushReq(f.tree.ID, "main", "", c1, c2)
	req.OperationId = "op-1"

	before := f.store.WriteTransactions()
	resp, err := f.svc.Push(ctx, req)
	if err != nil || !resp.GetAccepted() {
		t.Fatalf("push: %v %v", resp, err)
	}
	if got := f.store.WriteTransactions() - before; got != 1 {
		t.Fatalf("an accepted push used %d metadata transactions, want 1", got)
	}

	if f.tip("main") != c2.id {
		t.Fatalf("main = %s, want %s", f.tip("main"), c2.id)
	}
	for _, c := range []commit{c1, c2} {
		if _, err := f.store.GetSnapshot(f.ctx, c.id); err != nil {
			t.Fatalf("snapshot %s: %v", c.id, err)
		}
	}
	log, err := ListReflog(f.ctx, f.store, f.tree.ID, "main", 0)
	if err != nil || len(log) != 1 || log[0].NewTip != c2.id || log[0].Count != 2 || log[0].Actor != "dave" {
		t.Fatalf("reflog = %+v, %v", log, err)
	}
	if n := f.pushAudits(); n != 1 {
		t.Fatalf("%d branch.push audit records, want 1", n)
	}
	// The stored response answers a retry without pushing again.
	before = f.store.WriteTransactions()
	again, err := f.svc.Push(ctx, req)
	if err != nil || !again.GetAccepted() || again.GetNewTip().GetValue() != c2.id {
		t.Fatalf("replay: %v %v", again, err)
	}
	if f.store.WriteTransactions() != before || f.pushAudits() != 1 {
		t.Fatal("a replayed push wrote to the store")
	}
}

// When the tip moved under the push, nothing of it is recorded.
func TestPushCommitRollsBackOnMovedTip(t *testing.T) {
	f := newBoltPushFixture(t)
	ctx := iam.WithPrincipal(f.ctx, f.dave)
	c1 := f.commit(map[string]string{"a.txt": "1"})
	if resp, err := f.svc.Push(ctx, pushReq(f.tree.ID, "main", "", c1)); err != nil || !resp.GetAccepted() {
		t.Fatalf("push: %v %v", resp, err)
	}
	c2 := f.commit(map[string]string{"a.txt": "2"}, c1)
	snap, err := snapshotFromPB(c2.rec)
	must(t, err)
	op := &pushOpRef{treeID: f.tree.ID, opID: "op-x", branch: "main"}
	err = f.svc.commitPush(ctx, &pushCommit{
		p: f.dave, t: f.tree, branch: "main", oldTip: "", newTip: c2.id,
		snaps: []*domain.Snapshot{&snap}, st: &pushState{}, details: map[string]string{}, op: op,
	})
	if !errors.Is(err, errTipMoved) {
		t.Fatalf("commitPush = %v, want errTipMoved", err)
	}
	if op.stored {
		t.Fatal("the idempotency record is marked stored")
	}
	if _, err := f.store.GetSnapshot(f.ctx, c2.id); !errors.Is(err, domain.ErrNotFound) {
		t.Fatalf("the snapshot of the refused push was stored: %v", err)
	}
	if log, _ := ListReflog(f.ctx, f.store, f.tree.ID, "main", 0); len(log) != 1 {
		t.Fatalf("reflog has %d entries, want 1", len(log))
	}
	if n := f.pushAudits(); n != 1 {
		t.Fatalf("%d branch.push audit records, want 1", n)
	}
	if f.tip("main") != c1.id {
		t.Fatalf("main moved to %s", f.tip("main"))
	}
}

// Concurrent pushes to different branches all land, each with its records.
func TestConcurrentPushesShareCommits(t *testing.T) {
	f := newBoltPushFixture(t)
	ctx := iam.WithPrincipal(f.ctx, f.dave)
	const n = 24
	commits := make([]commit, n)
	for i := range commits {
		commits[i] = f.commit(map[string]string{"f.txt": string(rune('a' + i))})
	}
	var wg sync.WaitGroup
	for i, c := range commits {
		wg.Add(1)
		go func() {
			defer wg.Done()
			branch := "b" + string(rune('a'+i))
			resp, err := f.svc.Push(ctx, pushReq(f.tree.ID, branch, "", c))
			if err != nil || !resp.GetAccepted() {
				t.Errorf("push %s: %v %v", branch, resp, err)
			}
		}()
	}
	wg.Wait()
	for i, c := range commits {
		branch := "b" + string(rune('a'+i))
		if f.tip(branch) != c.id {
			t.Errorf("%s = %s, want %s", branch, f.tip(branch), c.id)
		}
		if log, _ := ListReflog(f.ctx, f.store, f.tree.ID, branch, 0); len(log) != 1 {
			t.Errorf("%s: %d reflog entries, want 1", branch, len(log))
		}
	}
	if got := f.pushAudits(); got != n {
		t.Fatalf("%d branch.push audit records, want %d", got, n)
	}
}
