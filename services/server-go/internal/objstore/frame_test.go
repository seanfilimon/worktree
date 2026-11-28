package objstore

import (
	"bytes"
	"context"
	"os"
	"strings"
	"testing"

	"github.com/klauspost/compress/zstd"

	"github.com/seanfilimon/worktree/services/server-go/internal/hash"
)

func frameOf(t *testing.T, data []byte, level zstd.EncoderLevel) []byte {
	t.Helper()
	enc, err := zstd.NewWriter(nil, zstd.WithEncoderLevel(level))
	if err != nil {
		t.Fatal(err)
	}
	return enc.EncodeAll(data, nil)
}

// A caller's zstd frame becomes the stored file, byte for byte after the
// magic, and reads back as the content.
func TestPutDeferredFrameKeepsTheFrame(t *testing.T) {
	ctx := context.Background()
	s := NewWithOptions(t.TempDir(), Options{Compress: true})
	data := []byte(strings.Repeat("the quick brown fox jumps over the lazy dog\n", 200))
	// A level the store itself does not use, so its own encoding differs.
	frame := frameOf(t, data, zstd.SpeedFastest)
	h := hash.Sum(data)
	if stored, err := s.PutDeferredFrame(ctx, h, data, frame); err != nil || !stored {
		t.Fatalf("PutDeferredFrame: stored=%v err=%v", stored, err)
	}
	if err := s.Flush(ctx); err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(s.objectPath(h))
	if err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(raw, append(append([]byte(nil), CompressedMagic[:]...), frame...)) {
		t.Fatal("the stored file is not the magic followed by the caller's frame")
	}
	got, err := s.Get(ctx, h)
	if err != nil || !bytes.Equal(got, data) {
		t.Fatalf("Get: %v", err)
	}
}

// The frame is only kept where the store would have compressed anyway.
func TestPutDeferredFrameFollowsTheStoreRules(t *testing.T) {
	ctx := context.Background()
	text := []byte(strings.Repeat("compressible text ", 100))
	for _, tc := range []struct {
		name     string
		compress bool
		data     []byte
		frame    func(data []byte) []byte
		wantRaw  bool
	}{
		{"compression off", false, text, nil, true},
		{"below the size threshold", true, text[:CompressMinSize-1], nil, true},
		{"frame that saves under 10 %", true, text, func(d []byte) []byte {
			// A valid but useless frame: nearly as large as the content.
			return append(frameOf(t, d[:1], zstd.SpeedFastest), make([]byte, len(d))...)
		}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s := NewWithOptions(t.TempDir(), Options{Compress: tc.compress})
			frame := frameOf(t, tc.data, zstd.SpeedFastest)
			if tc.frame != nil {
				frame = tc.frame(tc.data)
			}
			h := hash.Sum(tc.data)
			if _, err := s.PutDeferredFrame(ctx, h, tc.data, frame); err != nil {
				t.Fatal(err)
			}
			raw, err := os.ReadFile(s.objectPath(h))
			if err != nil {
				t.Fatal(err)
			}
			if bytes.Contains(raw, frame) {
				t.Fatal("the caller's frame was stored")
			}
			if tc.wantRaw != bytes.Equal(raw, tc.data) {
				t.Fatalf("stored raw = %v, want %v", bytes.Equal(raw, tc.data), tc.wantRaw)
			}
			if got, err := s.Get(ctx, h); err != nil || !bytes.Equal(got, tc.data) {
				t.Fatalf("Get: %v", err)
			}
		})
	}
}

// Content that begins with the magic must be stored compressed; a frame
// is as good as the store's own encoding for that.
func TestPutDeferredFrameForContentWithMagic(t *testing.T) {
	ctx := context.Background()
	s := New(t.TempDir()) // compression off
	data := append(append([]byte(nil), CompressedMagic[:]...), []byte("looks like a stored object")...)
	h := hash.Sum(data)
	if _, err := s.PutDeferredFrame(ctx, h, data, frameOf(t, data, zstd.SpeedFastest)); err != nil {
		t.Fatal(err)
	}
	if got, err := s.Get(ctx, h); err != nil || !bytes.Equal(got, data) {
		t.Fatalf("Get: %q %v", got, err)
	}
}

// A fan-out directory removed behind the store's back is created again.
func TestPutRecreatesRemovedFanoutDir(t *testing.T) {
	ctx := context.Background()
	s := New(t.TempDir())
	a := []byte("first")
	ha := hash.Sum(a)
	if _, err := s.PutDeferred(ctx, ha, a); err != nil {
		t.Fatal(err)
	}
	if err := os.RemoveAll(s.fanoutDir(ha)); err != nil {
		t.Fatal(err)
	}
	// Any object with the same first hash byte lands in that directory;
	// storing the same object again is the simplest one.
	if stored, err := s.PutDeferred(ctx, ha, a); err != nil || !stored {
		t.Fatalf("PutDeferred after the directory was removed: stored=%v err=%v", stored, err)
	}
	if got, err := s.Get(ctx, ha); err != nil || !bytes.Equal(got, a) {
		t.Fatalf("Get: %v", err)
	}
}
