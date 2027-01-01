package greet

import "testing"

func TestMessage(t *testing.T) {
	if got, want := Message("go"), "[WELD] hello, go"; got != want {
		t.Fatalf("Message() = %q, want %q", got, want)
	}
}
