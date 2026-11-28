package syncsvc

import (
	"errors"
	"fmt"
	"io"
	"math/rand"
	"testing"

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
