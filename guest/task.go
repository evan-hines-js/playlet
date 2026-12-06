// This static helper runs as the sandbox user inside the workload's filesystem.
// Playlet stages it alongside the image files, including for FROM scratch images.
package main

import (
	"bufio"
	"bytes"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"time"
)

type workload struct {
	Image   string   `json:"image"`
	Command []string `json:"command"`
	Env     []string `json:"env"`
	Workdir string   `json:"workdir"`
}
type input struct {
	Task      workload        `json:"task"`
	Progress  bool            `json:"progress"`
	Handle    string          `json:"handle"`
	Variables json.RawMessage `json:"variables"`
}
type capture struct {
	data      bytes.Buffer
	truncated bool
}

func (c *capture) Write(p []byte) (int, error) {
	n := len(p)
	room := 16384 - c.data.Len()
	if n > room {
		p = p[:room]
		c.truncated = true
	}
	c.data.Write(p)
	return n, nil
}
func (c *capture) text() string {
	s := strings.ToValidUTF8(c.data.String(), "�")
	if c.truncated {
		s += "… [truncated]"
	}
	return s
}

// Forward progress on a separate descriptor. The launcher owns the result and checkpoint frames.
func forwardProgress(r io.Reader, output io.Writer) {
	lines := bufio.NewReaderSize(r, 4096)
	remaining := 384 << 10
	oversized := false
	for {
		line, err := lines.ReadSlice('\n')
		if err == bufio.ErrBufferFull {
			oversized = true
			continue
		}
		if !oversized && len(line) > 0 && err == nil && len(line)+17 <= remaining {
			fmt.Fprintf(output, "PLAYLET_PROGRESS %s", line)
			remaining -= len(line) + 17
		}
		oversized = false
		if err != nil {
			return
		}
	}
}

func execute(in input) (int, string, string, error) {
	t := in.Task
	if len(t.Command) == 0 {
		return -1, "", "", errors.New("image has no command")
	}
	if err := os.Chdir(t.Workdir); err != nil {
		return -1, "", "", err
	}
	for _, kv := range t.Env {
		key, v, ok := strings.Cut(kv, "=")
		if ok {
			if err := os.Setenv(key, v); err != nil {
				return -1, "", "", err
			}
		}
	}
	program := t.Command[0]
	if !strings.ContainsRune(program, '/') {
		// OCI PATH may intentionally include the image's working directory.
		for _, dir := range filepath.SplitList(os.Getenv("PATH")) {
			file := filepath.Join(dir, program)
			if s, err := os.Stat(file); err == nil && s.Mode().IsRegular() && s.Mode()&0111 != 0 {
				program = "./" + file
				if filepath.IsAbs(file) {
					program = file
				}
				break
			}
		}
	}
	cmd := exec.Command(program, t.Command[1:]...)
	cmd.Args[0] = t.Command[0]
	cmd.Stdin = bytes.NewReader(in.Variables)
	var out, stderr capture
	cmd.Stdout = &out
	cmd.Stderr = &stderr
	// A background child retaining the output pipes must not hold up the report.
	cmd.WaitDelay = 2 * time.Second
	var progressRead, progressWrite *os.File
	var done chan struct{}
	if in.Progress {
		r, w, err := os.Pipe()
		if err != nil {
			return -1, "", "", err
		}
		progressRead, progressWrite = r, w
		cmd.ExtraFiles = []*os.File{w}
		cmd.Env = append(os.Environ(), "PLAYLET_PROGRESS_FD=3")
		done = make(chan struct{})
		go func() {
			defer close(done)
			forwardProgress(r, os.Stdout)
		}()
	}
	err := cmd.Start()
	if progressWrite != nil {
		progressWrite.Close()
	}
	if err == nil {
		fmt.Println("PLAYLET_STARTED")
		err = cmd.Wait()
	}
	if progressRead != nil {
		// A descendant may still own the descriptor after the task has exited.
		progressRead.SetReadDeadline(time.Now().Add(2 * time.Second))
		<-done
		progressRead.Close()
	}
	if err != nil {
		var exit *exec.ExitError
		if errors.As(err, &exit) {
			return exit.ExitCode(), out.text(), stderr.text(), err
		}
		return -1, out.text(), stderr.text(), err
	}
	return 0, out.text(), stderr.text(), nil
}
func main() {
	var envelope struct {
		Input      input `json:"input"`
		Checkpoint *struct {
			Archive []byte `json:"archive"`
			Save    bool   `json:"save"`
		} `json:"checkpoint"`
	}
	if err := json.NewDecoder(io.LimitReader(os.Stdin, 36<<20)).Decode(&envelope); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(2)
	}
	if c := envelope.Checkpoint; c != nil && len(c.Archive) > 0 {
		if err := os.WriteFile("/tmp/playlet-restore.tgz", c.Archive, 0600); err != nil {
			panic(err)
		}
	}
	in := envelope.Input
	code, out, stderr, err := execute(in)
	result := map[string]any{"status": "success", "outputs": map[string]string{"image": in.Task.Image, "handle": in.Handle, "stdout": out, "stderr": stderr, "exit_code": strconv.Itoa(code)}}
	if err != nil {
		result["status"] = "failure"
		result["message"] = fmt.Sprint("Image command failed: ", err)
	}
	if c := envelope.Checkpoint; c != nil && c.Save {
		f, e := os.Open("/tmp/playlet-checkpoint.tgz")
		if e != nil {
			panic(e)
		}
		st, e := f.Stat()
		if e != nil || !st.Mode().IsRegular() || st.Size() == 0 || st.Size() > 20<<20 {
			panic("Invalid workspace checkpoint or compressed size exceeds 20 MiB")
		}
		data, e := io.ReadAll(io.LimitReader(f, (20<<20)+1))
		f.Close()
		if e != nil || len(data) > 20<<20 {
			panic("Invalid checkpoint size")
		}
		value := base64.StdEncoding.EncodeToString(data)
		for len(value) > 0 {
			n := min(2048, len(value))
			fmt.Println("PLAYLET_STATE " + value[:n])
			value = value[n:]
		}
	}
	fmt.Print("PLAYLET_RESULT ")
	if err := json.NewEncoder(os.Stdout).Encode(result); err != nil {
		os.Exit(2)
	}
}
