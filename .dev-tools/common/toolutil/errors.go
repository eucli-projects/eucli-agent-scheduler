package toolutil

import (
	"fmt"
	"sort"
	"strings"
	"time"
)

// GuardCategory classifies legitimate protective limits.
type GuardCategory string

const (
	GuardResource GuardCategory = "resource-protection"
	GuardSecurity GuardCategory = "security-protection"
	GuardConfig   GuardCategory = "user-tunable"
	GuardExtreme  GuardCategory = "extreme-safeguard"
)

// Finding is the unified structured diagnostic for static checks and meta-checks.
type Finding struct {
	RuleID  string `json:"ruleId"`
	File    string `json:"file"`
	Line    int    `json:"line,omitempty"`
	Message string `json:"message"`
	FixHint string `json:"fixHint"`
}

func (f Finding) String() string {
	loc := f.File
	if f.Line > 0 {
		loc = fmt.Sprintf("%s:%d", f.File, f.Line)
	}
	if loc == "" {
		loc = "<repo>"
	}
	var b strings.Builder
	fmt.Fprintf(&b, "[%s] %s: %s", f.RuleID, loc, f.Message)
	if f.FixHint != "" {
		fmt.Fprintf(&b, " | 修复方向: %s", f.FixHint)
	}
	return b.String()
}

// SortFindings sorts diagnostics deterministically by RuleID, File, Line, and Message.
func SortFindings(findings []Finding) {
	sort.Slice(findings, func(i, j int) bool {
		if findings[i].RuleID != findings[j].RuleID {
			return findings[i].RuleID < findings[j].RuleID
		}
		if findings[i].File != findings[j].File {
			return findings[i].File < findings[j].File
		}
		if findings[i].Line != findings[j].Line {
			return findings[i].Line < findings[j].Line
		}
		return findings[i].Message < findings[j].Message
	})
}

// TimeoutError reports exact phase, configured threshold, and elapsed duration.
type TimeoutError struct {
	Phase     string
	Threshold time.Duration
	Elapsed   time.Duration
}

func (e *TimeoutError) Error() string {
	return fmt.Sprintf("timeout in phase %q (threshold=%s, elapsed=%s)", e.Phase, e.Threshold, e.Elapsed.Round(time.Millisecond))
}

// GuardError reports which protective limit fired, why, and how to recover.
type GuardError struct {
	Category  GuardCategory
	GuardName string
	Reason    string
	Recovery  string
}

func (e *GuardError) Error() string {
	return fmt.Sprintf("[%s/%s] %s (recovery: %s)", e.Category, e.GuardName, e.Reason, e.Recovery)
}
