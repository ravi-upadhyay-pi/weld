package format

import "strings"

func Bracket(label, text string) string {
	return "[" + strings.ToUpper(label) + "] " + text
}
