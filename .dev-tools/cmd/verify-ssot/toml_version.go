package main

import (
	"fmt"
	"strconv"
	"strings"
)

type tomlVersionScanner struct {
	targetSection  string
	targetKey      string
	curSection     string
	multilineDelim string
	bracketDepth   int
	found          bool
	version        string
}

func extractTOMLSectionVersion(targetSection, targetKey, content string) (string, bool, error) {
	scanner := &tomlVersionScanner{
		targetSection: targetSection,
		targetKey:     targetKey,
	}
	lines := strings.Split(strings.ReplaceAll(content, "\r\n", "\n"), "\n")
	for idx, rawLine := range lines {
		if err := scanner.feedLine(rawLine, idx+1); err != nil {
			return "", false, err
		}
	}
	if scanner.multilineDelim != "" {
		return "", false, fmt.Errorf("TOML 多行字符串 (%s) 未闭合", scanner.multilineDelim)
	}
	if scanner.bracketDepth != 0 {
		return "", false, fmt.Errorf("TOML 括号层级未闭合 (depth=%d)", scanner.bracketDepth)
	}
	return scanner.version, scanner.found, nil
}

func (s *tomlVersionScanner) feedLine(rawLine string, lineNo int) error {
	if s.multilineDelim != "" {
		return s.consumeMultiline(rawLine, lineNo)
	}

	clean, openML, err := scanTOMLLine(rawLine)
	if err != nil {
		return fmt.Errorf("第 %d 行: %w", lineNo, err)
	}
	if openML != "" {
		s.multilineDelim = openML
	}
	if clean == "" {
		return nil
	}

	if s.bracketDepth > 0 {
		s.bracketDepth += tomlBracketDelta(clean)
		if s.bracketDepth < 0 {
			return fmt.Errorf("第 %d 行: 多余的闭合括号", lineNo)
		}
		return nil
	}

	if strings.HasPrefix(clean, "[") {
		sec, herr := parseTOMLSectionHeader(clean)
		if herr != nil {
			return fmt.Errorf("第 %d 行: %w", lineNo, herr)
		}
		s.curSection = sec
		return nil
	}

	return s.handleKeyValueLine(clean, openML != "", lineNo)
}

func (s *tomlVersionScanner) consumeMultiline(rawLine string, lineNo int) error {
	idx := findMultilineClose(rawLine, s.multilineDelim)
	if idx < 0 {
		return nil
	}
	rest := rawLine[idx+len(s.multilineDelim):]
	s.multilineDelim = ""

	clean, openML, err := scanTOMLLine(rest)
	if err != nil {
		return fmt.Errorf("第 %d 行: %w", lineNo, err)
	}
	if openML != "" {
		s.multilineDelim = openML
	}
	if clean != "" && s.bracketDepth > 0 {
		s.bracketDepth += tomlBracketDelta(clean)
		if s.bracketDepth < 0 {
			return fmt.Errorf("第 %d 行: 多余的闭合括号", lineNo)
		}
	}
	return nil
}

func (s *tomlVersionScanner) handleKeyValueLine(clean string, openedMultiline bool, lineNo int) error {
	rawKey, val, ok := splitTOMLKeyValue(clean)
	if !ok {
		return fmt.Errorf("第 %d 行: TOML 键值行缺少 '='", lineNo)
	}
	parts := splitTOMLDottedKey(rawKey)
	if len(parts) == 0 {
		return fmt.Errorf("第 %d 行: TOML 键名非法", lineNo)
	}

	sec := resolveKeySection(s.curSection, parts[:len(parts)-1])
	leaf := parts[len(parts)-1]

	if !openedMultiline {
		delta := tomlBracketDelta(val)
		if delta < 0 {
			return fmt.Errorf("第 %d 行: 括号不匹配", lineNo)
		}
		s.bracketDepth += delta
	}

	if sec != s.targetSection || leaf != s.targetKey {
		return nil
	}
	if openedMultiline {
		return fmt.Errorf("第 %d 行: %s.%s 不支持多行字符串", lineNo, s.targetSection, s.targetKey)
	}
	return s.parseTargetVersionValue(val, lineNo)
}

func (s *tomlVersionScanner) parseTargetVersionValue(val string, lineNo int) error {
	trimmed := strings.TrimSpace(val)
	if trimmed == "" {
		return fmt.Errorf("第 %d 行: %s.%s 不能为空", lineNo, s.targetSection, s.targetKey)
	}
	// Cargo workspace inheritance: version = { workspace = true }
	if strings.HasPrefix(trimmed, "{") && strings.HasSuffix(trimmed, "}") {
		return nil
	}
	parsed, err := parseStrictTOMLString(trimmed)
	if err != nil {
		return fmt.Errorf("第 %d 行: %s.%s 须为字符串 (%w)", lineNo, s.targetSection, s.targetKey, err)
	}
	parsed = strings.TrimSpace(parsed)
	if parsed == "" {
		return nil
	}
	s.version = parsed
	s.found = true
	return nil
}

func resolveKeySection(curSection string, prefix []string) string {
	if len(prefix) == 0 {
		return curSection
	}
	joined := strings.Join(prefix, ".")
	if curSection == "" {
		return joined
	}
	return curSection + "." + joined
}

func scanTOMLLine(line string) (string, string, error) {
	for i := 0; i < len(line); i++ {
		if strings.HasPrefix(line[i:], `"""`) {
			next, closed := advanceMultilineOnSameLine(line, i+3, `"""`)
			if !closed {
				return strings.TrimSpace(line[:i+3]), `"""`, nil
			}
			i = next - 1
			continue
		}
		if strings.HasPrefix(line[i:], `'''`) {
			next, closed := advanceMultilineOnSameLine(line, i+3, `'''`)
			if !closed {
				return strings.TrimSpace(line[:i+3]), `'''`, nil
			}
			i = next - 1
			continue
		}
		switch line[i] {
		case '"':
			end, err := scanDoubleQuoted(line, i)
			if err != nil {
				return "", "", err
			}
			i = end
		case '\'':
			end, err := scanSingleQuoted(line, i)
			if err != nil {
				return "", "", err
			}
			i = end
		case '#':
			return strings.TrimSpace(line[:i]), "", nil
		}
	}
	return strings.TrimSpace(line), "", nil
}

func advanceMultilineOnSameLine(line string, start int, delim string) (int, bool) {
	idx := findMultilineClose(line[start:], delim)
	if idx < 0 {
		return len(line), false
	}
	return start + idx + len(delim), true
}

func findMultilineClose(s, delim string) int {
	if delim == `'''` {
		return strings.Index(s, delim)
	}
	escaped := false
	for i := 0; i < len(s); i++ {
		if escaped {
			escaped = false
			continue
		}
		if s[i] == '\\' {
			escaped = true
			continue
		}
		if strings.HasPrefix(s[i:], delim) {
			return i
		}
	}
	return -1
}

func scanDoubleQuoted(line string, start int) (int, error) {
	escaped := false
	for i := start + 1; i < len(line); i++ {
		if escaped {
			escaped = false
			continue
		}
		if line[i] == '\\' {
			escaped = true
			continue
		}
		if line[i] == '"' {
			return i, nil
		}
	}
	return 0, fmt.Errorf("未闭合的双引号字符串")
}

func scanSingleQuoted(line string, start int) (int, error) {
	for i := start + 1; i < len(line); i++ {
		if line[i] == '\'' {
			return i, nil
		}
	}
	return 0, fmt.Errorf("未闭合的单引号字符串")
}

func parseTOMLSectionHeader(clean string) (string, error) {
	var inner string
	switch {
	case strings.HasPrefix(clean, "[["):
		if !strings.HasSuffix(clean, "]]") || len(clean) <= 4 {
			return "", fmt.Errorf("TOML 数组表头语法非法: %s", clean)
		}
		inner = strings.TrimSpace(clean[2 : len(clean)-2])
	case strings.HasPrefix(clean, "["):
		if !strings.HasSuffix(clean, "]") || len(clean) <= 2 {
			return "", fmt.Errorf("TOML 节头语法非法: %s", clean)
		}
		inner = strings.TrimSpace(clean[1 : len(clean)-1])
	default:
		return "", fmt.Errorf("TOML 节头语法非法: %s", clean)
	}
	parts := splitTOMLDottedKey(inner)
	if len(parts) == 0 {
		return "", fmt.Errorf("TOML 节头不能为空: %s", clean)
	}
	return strings.Join(parts, "."), nil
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

func parseStrictTOMLString(raw string) (string, error) {
	if len(raw) < 2 {
		return "", fmt.Errorf("非法字符串值 %q", raw)
	}
	if raw[0] == '"' && raw[len(raw)-1] == '"' {
		u, err := strconv.Unquote(raw)
		if err != nil {
			return "", err
		}
		return u, nil
	}
	if raw[0] == '\'' && raw[len(raw)-1] == '\'' {
		return raw[1 : len(raw)-1], nil
	}
	return "", fmt.Errorf("非法字符串值 %q", raw)
}
