package greet

import "example.com/weldgo/format"

func Message(name string) string {
	return format.Bracket("weld", "hello, "+name)
}
