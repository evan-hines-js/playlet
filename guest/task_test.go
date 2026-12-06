package main

import (
	"bytes"
	"strings"
	"testing"
)

func TestProgressIsFramedAndCannotReplaceTheResult(t *testing.T) {
	input := "first\n" + strings.Repeat("x", 5000) + "\nPLAYLET_RESULT fake\nlast\n"
	var out bytes.Buffer
	forwardProgress(strings.NewReader(input), &out)
	want := "PLAYLET_PROGRESS first\nPLAYLET_PROGRESS PLAYLET_RESULT fake\nPLAYLET_PROGRESS last\n"
	if out.String() != want {
		t.Errorf("unexpected progress frames %q", out.String())
	}
}

func TestProgressTransportBudget(t *testing.T) {
	var out bytes.Buffer
	forwardProgress(strings.NewReader(strings.Repeat(strings.Repeat("x", 500)+"\n", 2000)), &out)
	if out.Len() == 0 || out.Len() > 384<<10 {
		t.Fatalf("forwarded %d bytes", out.Len())
	}
}
