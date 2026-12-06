package main

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestImageArchive(t *testing.T) {
	for _, tc := range []struct {
		name      string
		path      string
		limit     int64
		wantError string
	}{
		{"files and launcher", "./bin/app", 5, ""},
		{"expanded size", "bin/app", 4, "size"},
		{"reserved name", "./playlet-task", 5, "reserved"},
		{"reserved directory", "playlet-task/data", 5, "reserved"},
		{"invalid path", "bin/../app", 5, "path"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var image, out bytes.Buffer
			tw := tar.NewWriter(&image)
			if err := tw.WriteHeader(&tar.Header{Name: tc.path, Mode: 0555, Size: 5}); err != nil {
				t.Fatal(err)
			}
			if _, err := io.WriteString(tw, "image"); err != nil {
				t.Fatal(err)
			}
			if err := tw.Close(); err != nil {
				t.Fatal(err)
			}
			launcherPath := filepath.Join(t.TempDir(), "launcher")
			if err := os.WriteFile(launcherPath, []byte("launcher"), 0600); err != nil {
				t.Fatal(err)
			}
			launcher, err := os.Open(launcherPath)
			if err != nil {
				t.Fatal(err)
			}
			defer launcher.Close()
			err = archive(&image, &out, launcher, tc.limit)
			if tc.wantError != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantError) {
					t.Fatalf("unexpected error %v", err)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			gz, err := gzip.NewReader(&out)
			if err != nil {
				t.Fatal(err)
			}
			defer gz.Close()
			tr := tar.NewReader(gz)
			for _, entry := range []struct{ name, data string }{{tc.path, "image"}, {helper, "launcher"}} {
				h, err := tr.Next()
				if err != nil {
					t.Fatal(err)
				}
				data, err := io.ReadAll(tr)
				if err != nil || h.Name != entry.name || h.Mode != 0555 || string(data) != entry.data {
					t.Fatalf("unexpected archive entry %q mode %o data %q error %v", h.Name, h.Mode, data, err)
				}
			}
			if _, err := tr.Next(); err != io.EOF {
				t.Fatalf("unexpected trailing entry: %v", err)
			}
		})
	}
}

func TestArchiveRequiresCompleteInputWithinCumulativeBudget(t *testing.T) {
	var image bytes.Buffer
	tw := tar.NewWriter(&image)
	for _, name := range []string{"first", "second"} {
		if err := tw.WriteHeader(&tar.Header{Name: name, Mode: 0444, Size: 4}); err != nil {
			t.Fatal(err)
		}
		if _, err := io.WriteString(tw, "data"); err != nil {
			t.Fatal(err)
		}
	}
	if err := tw.Close(); err != nil {
		t.Fatal(err)
	}
	// After the first 512-byte header, two payload bytes leave that entry incomplete.
	for _, tc := range []struct {
		name  string
		limit int64
		input []byte
		ok    bool
	}{
		{"exact total", 8, image.Bytes(), true},
		{"one byte over total", 7, image.Bytes(), false},
		{"interrupted export", 8, image.Bytes()[:514], false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			launcher, err := os.CreateTemp(t.TempDir(), "launcher")
			if err != nil {
				t.Fatal(err)
			}
			defer launcher.Close()
			err = archive(bytes.NewReader(tc.input), io.Discard, launcher, tc.limit)
			if (err == nil) != tc.ok {
				t.Fatalf("expected success %v, got %v", tc.ok, err)
			}
		})
	}
}
