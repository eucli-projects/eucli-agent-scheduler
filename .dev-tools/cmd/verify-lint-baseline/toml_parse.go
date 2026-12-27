package main

import (
	"strconv"
	"strings"
)

type tomlEntry struct {
	raw  string
	line int
}

type tomlDoc struct {
	sections map[string]bool
	values   map[string]map[string]tomlEntry
}

func parseTOML(content string) *tomlDoc {
	doc := &tomlDoc{
		sections: make(map[string]bool),
		values:   make(map[string]map[string]tomlEntry),
	}
	lines := strings.Split(strings.ReplaceAll(content, "\r\n", "\n"), "\n")
	curSection := ""
	pendingKey := ""
	pendingLine := 0
	var pendingVal strings.Builder
	bracketDepth := 0

	flushPending := func() {
		if pendingKey == "" {
			return
		}
		doc.recordKeyValue(curSection, pendingKey, strings.TrimSpace(pendingVal.String()), pendingLine)
		pendingKey = ""
		pendingLine = 0
		pendingVal.Reset()
		bracketDepth = 0
	}

	for idx, rawLine := range lines {
		lineNo := idx + 1
		clean := stripTOMLComment(rawLine)
		if clean == "" {
			continue
		}
		if pendingKey != "" {
			pendingVal.WriteByte(' ')
			pendingVal.WriteString(clean)
			bracketDepth += tomlBracketDelta(clean)
			if bracketDepth <= 0 {
				flushPending()
			}
			continue
		}
		if sec, ok := parseTOMLHeader(clean); ok {
			curSection = sec
			doc.sections[sec] = true
			continue
		}
		key, val, ok := splitTOMLKeyValue(clean)
		if !ok {
			continue
		}
		depth := tomlBracketDelta(val)
		if depth > 0 {
			pendingKey = key
			pendingLine = lineNo
			pendingVal.WriteString(val)
			bracketDepth = depth
			continue
		}
		doc.recordKeyValue(curSection, key, val, lineNo)
	}
	flushPending()
	return doc
}

func (d *tomlDoc) recordKeyValue(curSection, rawKey, val string, line int) {
	parts := splitTOMLDottedKey(rawKey)
	if len(parts) == 0 {
		return
	}
	sec := curSection
	if len(parts) > 1 {
		prefix := strings.Join(parts[:len(parts)-1], ".")
		if sec == "" {
			sec = prefix
		} else {
			sec = sec + "." + prefix
		}
		d.sections[sec] = true
	}
	leaf := parts[len(parts)-1]
	if d.values[sec] == nil {
		d.values[sec] = make(map[string]tomlEntry)
	}
	d.values[sec][leaf] = tomlEntry{raw: val, line: line}
}

func (d *tomlDoc) hasSection(sec string) bool {
	return d.sections[sec]
}

func (d *tomlDoc) hasSectionPrefix(prefix string) bool {
	if d.sections[prefix] {
		return true
	}
	dot := prefix + "."
	for sec := range d.sections {
		if strings.HasPrefix(sec, dot) {
			return true
		}
	}
	return false
}

func (d *tomlDoc) get(section, key string) (tomlEntry, bool) {
	m := d.values[section]
	if m == nil {
		return tomlEntry{}, false
	}
	v, ok := m[key]
	return v, ok
}

func stripTOMLComment(line string) string {
	inSingle := false
	inDouble := false
	escaped := false
	for i := 0; i < len(line); i++ {
		ch := line[i]
		if inDouble {
			if escaped {
				escaped = false
				continue
			}
			if ch == '\\' {
				escaped = true
				continue
			}
			if ch == '"' {
				inDouble = false
			}
			continue
		}
		if inSingle {
			if ch == '\'' {
				inSingle = false
			}
			continue
		}
		switch ch {
		case '"':
			inDouble = true
		case '\'':
			inSingle = true
		case '#':
			return strings.TrimSpace(line[:i])
		}
	}
	return strings.TrimSpace(line)
}

func parseTOMLHeader(clean string) (string, bool) {
	inner := ""
	switch {
	case strings.HasPrefix(clean, "[[") && strings.HasSuffix(clean, "]]"):
		inner = strings.TrimSpace(clean[2 : len(clean)-2])
	case strings.HasPrefix(clean, "[") && strings.HasSuffix(clean, "]"):
		inner = strings.TrimSpace(clean[1 : len(clean)-1])
	default:
		return "", false
	}
	parts := splitTOMLDottedKey(inner)
	if len(parts) == 0 {
		return "", false
	}
	return strings.Join(parts, "."), true
}

func splitTOMLKeyValue(clean string) (string, string, bool) {
	inSingle := false
	inDouble := false
	escaped := false
	for i := 0; i < len(clean); i++ {
		ch := clean[i]
		if inDouble {
			if escaped {
				escaped = false
				continue
			}
			if ch == '\\' {
				escaped = true
				continue
			}
			if ch == '"' {
				inDouble = false
			}
			continue
		}
		if inSingle {
			if ch == '\'' {
				inSingle = false
			}
			continue
		}
		switch ch {
		case '"':
			inDouble = true
		case '\'':
			inSingle = true
		case '=':
			k := strings.TrimSpace(clean[:i])
			v := strings.TrimSpace(clean[i+1:])
			if k == "" {
				return "", "", false
			}
			return k, v, true
		}
	}
	return "", "", false
}

func splitTOMLDottedKey(raw string) []string {
	var parts []string
	var cur strings.Builder
	inSingle := false
	inDouble := false
	for i := 0; i < len(raw); i++ {
		ch := raw[i]
		switch {
		case ch == '"' && !inSingle:
			inDouble = !inDouble
		case ch == '\'' && !inDouble:
			inSingle = !inSingle
		case ch == '.' && !inSingle && !inDouble:
			if seg := strings.TrimSpace(cur.String()); seg != "" {
				parts = append(parts, seg)
			}
			cur.Reset()
		default:
			cur.WriteByte(ch)
		}
	}
	if seg := strings.TrimSpace(cur.String()); seg != "" {
		parts = append(parts, seg)
	}
	return parts
}

func tomlBracketDelta(s string) int {
	delta := 0
	inSingle := false
	inDouble := false
	escaped := false
	for i := 0; i < len(s); i++ {
		ch := s[i]
		if inDouble {
			if escaped {
				escaped = false
				continue
			}
			if ch == '\\' {
				escaped = true
				continue
			}
			if ch == '"' {
				inDouble = false
			}
			continue
		}
		if inSingle {
			if ch == '\'' {
				inSingle = false
			}
			continue
		}
		switch ch {
		case '"':
			inDouble = true
		case '\'':
			inSingle = true
		case '[', '{':
			delta++
		case ']', '}':
			delta--
		}
	}
	return delta
}

func parseTOMLString(raw string) (string, bool) {
	t := strings.TrimSpace(raw)
	if len(t) < 2 {
		return "", false
	}
	if t[0] == '"' && t[len(t)-1] == '"' {
		u, err := strconv.Unquote(t)
		if err != nil {
			return t[1 : len(t)-1], true
		}
		return u, true
	}
	if t[0] == '\'' && t[len(t)-1] == '\'' {
		return t[1 : len(t)-1], true
	}
	return "", false
}

func parseTOMLBool(raw string) (bool, bool) {
	switch strings.TrimSpace(raw) {
	case "true":
		return true, true
	case "false":
		return false, true
	default:
		return false, false
	}
}

func splitTOMLTopLevelItems(inner string) []string {
	var items []string
	var cur strings.Builder
	inSingle := false
	inDouble := false
	escaped := false
	depth := 0

	for i := 0; i < len(inner); i++ {
		ch := inner[i]
		if inDouble {
			cur.WriteByte(ch)
			if escaped {
				escaped = false
				continue
			}
			if ch == '\\' {
				escaped = true
				continue
			}
			if ch == '"' {
				inDouble = false
			}
			continue
		}
		if inSingle {
			cur.WriteByte(ch)
			if ch == '\'' {
				inSingle = false
			}
			continue
		}
		switch ch {
		case '"':
			inDouble = true
			cur.WriteByte(ch)
		case '\'':
			inSingle = true
			cur.WriteByte(ch)
		case '[', '{':
			depth++
			cur.WriteByte(ch)
		case ']', '}':
			depth--
			cur.WriteByte(ch)
		case ',':
			if depth == 0 {
				if t := strings.TrimSpace(cur.String()); t != "" {
					items = append(items, t)
				}
				cur.Reset()
			} else {
				cur.WriteByte(ch)
			}
		default:
			cur.WriteByte(ch)
		}
	}
	if t := strings.TrimSpace(cur.String()); t != "" {
		items = append(items, t)
	}
	return items
}

func parseTOMLStringArray(raw string) ([]string, bool) {
	t := strings.TrimSpace(raw)
	if !strings.HasPrefix(t, "[") || !strings.HasSuffix(t, "]") {
		return nil, false
	}
	inner := strings.TrimSpace(t[1 : len(t)-1])
	if inner == "" {
		return []string{}, true
	}
	items := splitTOMLTopLevelItems(inner)
	out := make([]string, 0, len(items))
	for _, item := range items {
		if s, ok := parseTOMLString(item); ok {
			out = append(out, s)
		}
	}
	return out, true
}

func parseTOMLInlineTable(raw string) (map[string]string, bool) {
	t := strings.TrimSpace(raw)
	if !strings.HasPrefix(t, "{") || !strings.HasSuffix(t, "}") {
		return nil, false
	}
	inner := strings.TrimSpace(t[1 : len(t)-1])
	out := make(map[string]string)
	if inner == "" {
		return out, true
	}
	for _, item := range splitTOMLTopLevelItems(inner) {
		k, v, ok := splitTOMLKeyValue(item)
		if !ok {
			continue
		}
		out[strings.Trim(strings.TrimSpace(k), `"'`)] = strings.TrimSpace(v)
	}
	return out, true
}
