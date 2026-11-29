package syncsvc

import (
	"errors"
	"fmt"
	"io"
	"math/rand"
	"testing"

	"github.com/seanfilimon/worktree/services/server-go/internal/domain"
	"github.com/seanfilimon/worktree/services/server-go/internal/hash"
	"github.com/seanfilimon/worktree/services/server-go/internal/proto/syncpb"
)

// BenchmarkDownloadPack: a clone's download of a pushed tree (every object
// of one snapshot) through the gRPC handler, from the on-disk store.
func BenchmarkDownloadPack(b *testing.B) {
	for _, tc := range []struct{ files, size int }{{2000, 4 << 10}, {200, 256 << 10}} {
		b.Run(fmt.Sprintf("files=%d/size=%d", tc.files, tc.size), func(b *testing.B) {
			h, _ := packHarness(b)
			ctx := h.as("alice")
			tree := h.newTree("dl")
			r := rand.New(rand.NewSource(1))
			files := make(map[string]string, tc.files)
			for i := range tc.files {
				files[fmt.Sprintf("dir%02d/file%05d.txt", i%50, i)] = string(sourceLike(r, tc.size))
			}
			c := makeCommit(tree, files)
			h.upload(ctx, c)
			h.mustPush(ctx, pushReq(tree, "main", "", c))
			req := &syncpb.DownloadPackRequest{TreeId: &syncpb.TreeId{Value: tree}}
			for _, o := range c.objects {
				req.Want = append(req.Want, o.GetHash())
			}
			b.SetBytes(int64(tc.files * tc.size))
			b.ResetTimer()
			for range b.N {
				s, err := h.client.DownloadPack(ctx, req)
				if err != nil {
					b.Fatal(err)
				}
				n := 0
				for {
					chunk, err := s.Recv()
					if errors.Is(err, io.EOF) {
						break
					}
					if err != nil {
						b.Fatal(err)
					}
					n += len(chunk.GetData())
				}
				if n == 0 {
					b.Fatal("empty pack")
				}
			}
		})
	}
}

// deepHistory stores a linear history of depth snapshots on main (every
// snapshot changes a.txt; only the one at index special has "special" in
// b.txt) and returns the tip and that special commit.
func deepHistory(t testing.TB, f *boltPushFixture, depth, special int) (tip, marked commit) {
	t.Helper()
	var parent []commit
	var snaps []*domain.Snapshot
	for i := range depth {
		files := map[string]string{"a.txt": fmt.Sprint(i), "b.txt": "same"}
		if i == special {
			files["b.txt"] = "special"
		}
		tip = makeCommit(f.tree.ID, files, parent...)
		for _, o := range tip.objects {
			if _, err := f.objects.PutDeferred(f.ctx, hash.Hash(o.GetHash().GetValue()), o.GetData()); err != nil {
				t.Fatal(err)
			}
		}
		if i == special {
			marked = tip
		}
		snap, err := snapshotFromPB(tip.rec)
		if err != nil {
			t.Fatal(err)
		}
		snaps = append(snaps, &snap)
		parent = []commit{tip}
	}
	must(t, f.objects.Flush(f.ctx))
	must(t, f.store.PutSnapshots(f.ctx, snaps))
	must(t, f.store.CompareAndSwapBranchTip(f.ctx, f.tree.ID, "main", "", tip.id))
	return tip, marked
}

func wantedOf(c commit) []hash.Hash {
	var out []hash.Hash
	for _, o := range c.objects {
		out = append(out, hash.Hash(o.GetHash().GetValue()))
	}
	return out
}

// reachable reads the history in pages; objects that only an old snapshot
// references are still found, and unknown ones are not.
func TestReachableFindsObjectsDeepInHistory(t *testing.T) {
	f := newBoltPushFixture(t)
	const depth = 3*reachablePage*4 + 7 // several pages
	tip, old := deepHistory(t, f, depth, 2)
	for name, c := range map[string]commit{"tip": tip, "old": old} {
		wanted := wantedOf(c)
		r, err := f.svc.reachable(f.ctx, f.tree, f.dave, wanted)
		if err != nil || len(r.kind) != len(wanted) {
			t.Fatalf("%s: found %d of %d objects, %v", name, len(r.kind), len(wanted), err)
		}
	}
	// Both at once, plus a hash the tree does not have.
	wanted := append(append(wantedOf(tip), wantedOf(old)...), hash.Sum([]byte("nowhere")))
	r, err := f.svc.reachable(f.ctx, f.tree, f.dave, wanted)
	if err != nil {
		t.Fatal(err)
	}
	for _, h := range append(wantedOf(tip), wantedOf(old)...) {
		if _, ok := r.kind[h]; !ok {
			t.Fatalf("object %s not found", h.Hex())
		}
	}
	if _, found := r.kind[hash.Sum([]byte("nowhere"))]; found {
		t.Fatal("an object of no snapshot was found")
	}
}

// BenchmarkReachableDeepHistory: resolving the objects of the newest
// snapshot of a branch with a long history (what every fetch, pull and
// clone starts with), on the bbolt store.
func BenchmarkReachableDeepHistory(b *testing.B) {
	for _, depth := range []int{100, 5000} {
		f := newBoltPushFixture(b)
		tip, _ := deepHistory(b, f, depth, -1)
		wanted := wantedOf(tip)
		b.Run(fmt.Sprintf("snapshots=%d", depth), func(b *testing.B) {
			for range b.N {
				r, err := f.svc.reachable(f.ctx, f.tree, f.dave, wanted)
				if err != nil || len(r.kind) != len(wanted) {
					b.Fatalf("reachable: %d of %d, %v", len(r.kind), len(wanted), err)
				}
			}
		})
	}
}
