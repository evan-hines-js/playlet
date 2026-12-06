// Stream crane's flattened OCI export into an OpenShell guest archive. Never
// extract an image entry on the worker host or execute a program from it here.
package main

import (
	"archive/tar"
	"compress/gzip"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"strconv"
	"strings"
)

const helper = "playlet-task"

func archive(input io.Reader, output io.Writer, executable *os.File, limit int64) error {
	compressed, err := gzip.NewWriterLevel(output, gzip.BestSpeed)
	if err != nil {
		return err
	}
	tw := tar.NewWriter(compressed)
	tr := tar.NewReader(input)
	var size int64
	for count := 0; ; count++ {
		h, err := tr.Next()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return err
		}
		name := path.Clean(h.Name)
		if count >= 1000000 || h.Size > limit-size {
			return errors.New("image exceeds the configured filesystem size or entry limit")
		}
		size += h.Size
		if path.IsAbs(h.Name) || name == ".." || strings.HasPrefix(name, "../") || strings.Contains("/"+h.Name+"/", "/../") {
			return errors.New("invalid image archive path")
		}
		if name == helper || strings.HasPrefix(name, helper+"/") {
			return errors.New("image collides with the reserved /playlet-task path")
		}
		if err := tw.WriteHeader(h); err != nil {
			return err
		}
		if _, err := io.Copy(tw, tr); err != nil {
			return err
		}
	}
	info, err := executable.Stat()
	if err != nil {
		return err
	}
	if err = tw.WriteHeader(&tar.Header{Name: helper, Typeflag: tar.TypeReg, Size: info.Size(), Mode: 0555}); err != nil {
		return err
	}
	if _, err = io.Copy(tw, executable); err != nil {
		return err
	}
	if err = tw.Close(); err != nil {
		return err
	}
	return compressed.Close()
}
func main() {
	if len(os.Args) != 3 {
		fmt.Fprintln(os.Stderr, "usage: image-rootfs STATIC_LAUNCHER MAX_UNPACKED_BYTES")
		os.Exit(2)
	}
	limit, err := strconv.ParseInt(os.Args[2], 10, 64)
	if err != nil || limit < 1 {
		fmt.Fprintln(os.Stderr, "invalid filesystem limit")
		os.Exit(2)
	}
	executable, err := os.Open(os.Args[1])
	if err == nil {
		defer executable.Close()
		err = archive(os.Stdin, os.Stdout, executable, limit)
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
