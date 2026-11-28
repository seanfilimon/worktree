package codesearch

import (
	"bytes"
	"context"
	"fmt"
	"runtime"
	"slices"
	"sort"
	"sync"
	"sync/atomic"
	"time"

	"google.golang.org/protobuf/proto"

	"github.com/seanfilimon/worktree/services/server-go/internal/content"
	"github.com/seanfilimon/worktree/services/server-go/internal/hash"
	"github.com/seanfilimon/worktree/services/server-go/internal/proto/syncpb"
)

// MaxFileSize is the largest file indexed (bytes); larger files are skipped.
const MaxFileSize = 1 << 20

// binarySniff is how many leading bytes are checked for a NUL byte.
const binarySniff = 8000

// Meta describes the index of one branch; the default branch's Meta is
// stored in the code_index_meta collection under the tree id.
type Meta struct {
	TreeID         string    `json:"tree_id"`
	Branch         string    `json:"branch"`
	SnapshotID     string    `json:"snapshot_id"`
	Manifest       string    `json:"manifest,omitempty"` // manifest hash (= segment) of the snapshot
	Files          int       `json:"files"`
	Bytes          int64     `json:"bytes"`
	Trigrams       int       `json:"trigrams"`
	Symbols        int       `json:"symbols"`
	SkippedBinary  int       `json:"skipped_binary"`
	SkippedLarge   int       `json:"skipped_large"`
	SkippedChunked int       `json:"skipped_chunked"`
	Reused         int       `json:"reused"` // files carried over from a previous index
	BuiltAt        time.Time `json:"built_at"`
	BuildMS        int64     `json:"build_ms"`
}

// metaOf combines a segment's statistics with branch information.
func metaOf(treeID, branch, snapshotID string, manifest hash.Hash, st segStats) Meta {
	m := Meta{TreeID: treeID, Branch: branch, SnapshotID: snapshotID,
		Files: st.Files, Bytes: st.Bytes, Trigrams: st.Trigrams, Symbols: st.Symbols,
		SkippedBinary: st.SkippedBinary, SkippedLarge: st.SkippedLarge, SkippedChunked: st.SkippedChunked,
		Reused: st.Reused, BuiltAt: st.BuiltAt, BuildMS: st.BuildMS}
	if !manifest.IsZero() {
		m.Manifest = manifest.Hex()
	}
	return m
}

// isBinary reports whether data looks like a binary file.
func isBinary(data []byte) bool {
	return bytes.IndexByte(data[:min(len(data), binarySniff)], 0) >= 0
}

// fileTrigrams returns the distinct trigrams of data, sorted. scratch is a
// 2^24-bit set that must be all zero on entry and is all zero on return.
func fileTrigrams(data []byte, scratch []uint64) []trigram {
	if len(data) < 3 {
		return nil
	}
	var out []trigram
	for i := 0; i+3 <= len(data); i++ {
		t := makeTrigram(data[i], data[i+1], data[i+2])
		w, bit := t>>6, uint64(1)<<(t&63)
		if scratch[w]&bit != 0 {
			continue
		}
		scratch[w] |= bit
		out = append(out, t)
	}
	for _, t := range out {
		scratch[t>>6] = 0
	}
	slices.Sort(out)
	return out
}

// reuseSet holds the content of files of earlier segments of a tree, so
// that unchanged blobs are not read from the object store again.
type reuseSet struct {
	text   map[hash.Hash][]byte
	binary map[hash.Hash]bool
}

func newReuseSet(segs ...*segment) *reuseSet {
	r := &reuseSet{text: map[hash.Hash][]byte{}, binary: map[hash.Hash]bool{}}
	for _, s := range segs {
		if s == nil {
			continue
		}
		for _, d := range s.docs {
			r.text[d.hash] = d.content
		}
		for _, b := range s.binary {
			r.binary[b.hash] = true
		}
	}
	return r
}

// readManifest loads and decodes a manifest object.
func (ix *Index) readManifest(ctx context.Context, h hash.Hash) (*syncpb.ManifestRecord, error) {
	raw, err := ix.d.Objects.Get(ctx, h)
	if err != nil {
		return nil, fmt.Errorf("codesearch: manifest %s: %v", h, err)
	}
	var m syncpb.ManifestRecord
	if err := proto.Unmarshal(raw, &m); err != nil {
		return nil, fmt.Errorf("codesearch: decode manifest %s: %w", h, err)
	}
	return &m, nil
}

// buildWindow is how many files buildSegment analyses at a time: enough to
// keep every worker busy, small enough that the per-file results waiting
// to be merged stay a few megabytes.
const buildWindow = 256

// buildWorkers caps the goroutines analysing files. Each one holds a 2 MiB
// trigram set, and past a handful the merge is the limit.
const buildWorkers = 8

// fileResult is what a worker found out about one manifest entry.
type fileResult struct {
	hash     hash.Hash
	data     []byte
	reused   bool
	large    bool
	binary   bool
	trigrams []trigram
	syms     []Symbol
	err      error
}

// buildSegment indexes the files of manifest m and returns the encoded
// segment. Blobs found in reuse are not read from the object store.
//
// Reading a blob, extracting its trigrams and finding its symbols depend
// on that file alone, so several files are analysed at once; the results
// are merged in path order, which makes the segment independent of how the
// work was scheduled.
func (ix *Index) buildSegment(ctx context.Context, m *syncpb.ManifestRecord, reuse *reuseSet) ([]byte, error) {
	start := time.Now()
	in := &segInput{postings: map[trigram][]uint32{}}
	entries := append([]*syncpb.ManifestEntry(nil), m.GetEntries()...)
	sort.Slice(entries, func(i, j int) bool { return entries[i].GetPath() < entries[j].GetPath() })

	// Entries that can be decided from the manifest alone are settled
	// here; the rest are analysed below.
	todo := entries[:0:0]
	for _, e := range entries {
		switch {
		case e.GetChunked():
			in.stats.SkippedChunked++
		case e.GetSize() > MaxFileSize:
			in.stats.SkippedLarge++
		default:
			todo = append(todo, e)
		}
	}

	workers := min(buildWorkers, runtime.GOMAXPROCS(0), max(1, len(todo)/16))
	scratch := make([][]uint64, workers)
	results := make([]fileResult, min(buildWindow, len(todo)))
	for lo := 0; lo < len(todo); lo += buildWindow {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		win := todo[lo:min(lo+buildWindow, len(todo))]
		res := results[:len(win)]
		var next atomic.Int64
		var wg sync.WaitGroup
		for w := range min(workers, len(win)) {
			wg.Add(1)
			go func() {
				defer wg.Done()
				for {
					i := int(next.Add(1)) - 1
					if i >= len(win) {
						return
					}
					if scratch[w] == nil {
						scratch[w] = make([]uint64, 1<<24/64)
					}
					res[i] = ix.analyse(ctx, win[i], reuse, scratch[w])
				}
			}()
		}
		wg.Wait()
		for i, e := range win {
			r := &res[i]
			switch {
			case r.err != nil:
				return nil, r.err
			case r.large:
				in.stats.SkippedLarge++
				continue
			case r.binary:
				in.binary = append(in.binary, skipEntry{path: e.GetPath(), hash: r.hash})
				in.stats.SkippedBinary++
				continue
			}
			if r.reused {
				in.stats.Reused++
			}
			id := uint32(len(in.docs))
			in.docs = append(in.docs, segDoc{path: e.GetPath(), hash: r.hash, content: r.data})
			in.stats.Bytes += int64(len(r.data))
			for _, t := range r.trigrams {
				in.postings[t] = append(in.postings[t], id)
			}
			for _, s := range r.syms {
				in.syms = append(in.syms, symbol{Name: s.Name, Kind: s.Kind, Line: s.Line, Container: s.Container, Signature: s.Signature, doc: id})
			}
			*r = fileResult{}
		}
	}
	in.stats.Files = len(in.docs)
	in.stats.Trigrams = len(in.postings)
	in.stats.Symbols = len(in.syms)
	in.stats.BuiltAt = time.Now().UTC()
	in.stats.BuildMS = time.Since(start).Milliseconds()
	return encodeSegment(in)
}

// analyse reads one file (unless reuse has it) and extracts what the
// segment stores about it. scratch is the caller's trigram set (see
// fileTrigrams).
func (ix *Index) analyse(ctx context.Context, e *syncpb.ManifestEntry, reuse *reuseSet, scratch []uint64) (r fileResult) {
	if r.hash, r.err = content.EntryHash(e); r.err != nil {
		return r
	}
	if reuse.binary[r.hash] {
		r.binary = true
		return r
	}
	if r.data, r.reused = reuse.text[r.hash]; !r.reused {
		data, err := ix.d.Objects.Get(ctx, r.hash)
		if err != nil {
			r.err = fmt.Errorf("codesearch: blob of %s: %v", e.GetPath(), err)
			return r
		}
		if len(data) > MaxFileSize {
			r.large = true
			return r
		}
		if isBinary(data) {
			r.binary = true
			return r
		}
		r.data = data
	}
	r.trigrams = fileTrigrams(r.data, scratch)
	r.syms = ExtractSymbols(e.GetPath(), r.data)
	return r
}

// candidates returns the ids (ascending, i.e. in path order) of the docs
// that satisfy q.
func (s *segment) candidates(q *tquery) []uint32 {
	ids, all := s.eval(q)
	if !all {
		return ids
	}
	out := make([]uint32, len(s.docs))
	for i := range out {
		out[i] = uint32(i)
	}
	return out
}

// eval returns the matching doc ids, or all=true when q matches every doc.
func (s *segment) eval(q *tquery) (ids []uint32, all bool) {
	switch q.op {
	case qAll:
		return nil, true
	case qNone:
		return nil, false
	case qAnd:
		var acc []uint32
		have := false
		for _, tr := range q.tri {
			p := s.postings(tr)
			if !have {
				acc, have = p, true
			} else {
				acc = intersect(acc, p)
			}
			if len(acc) == 0 {
				return nil, false
			}
		}
		for _, sub := range q.sub {
			ids, all := s.eval(sub)
			if all {
				continue
			}
			if !have {
				acc, have = ids, true
			} else {
				acc = intersect(acc, ids)
			}
			if len(acc) == 0 {
				return nil, false
			}
		}
		if !have {
			return nil, true
		}
		return acc, false
	case qOr:
		var acc []uint32
		for _, tr := range q.tri {
			acc = union(acc, s.postings(tr))
		}
		for _, sub := range q.sub {
			ids, all := s.eval(sub)
			if all {
				return nil, true
			}
			acc = union(acc, ids)
		}
		return acc, false
	}
	return nil, true
}

func intersect(a, b []uint32) []uint32 {
	out := make([]uint32, 0, min(len(a), len(b)))
	for i, j := 0, 0; i < len(a) && j < len(b); {
		switch {
		case a[i] < b[j]:
			i++
		case a[i] > b[j]:
			j++
		default:
			out = append(out, a[i])
			i++
			j++
		}
	}
	return out
}

func union(a, b []uint32) []uint32 {
	out := make([]uint32, 0, len(a)+len(b))
	i, j := 0, 0
	for i < len(a) && j < len(b) {
		switch {
		case a[i] < b[j]:
			out = append(out, a[i])
			i++
		case a[i] > b[j]:
			out = append(out, b[j])
			j++
		default:
			out = append(out, a[i])
			i++
			j++
		}
	}
	out = append(out, a[i:]...)
	return append(out, b[j:]...)
}
