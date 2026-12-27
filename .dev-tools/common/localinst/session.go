package localinst

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

const (
	defaultGitStatusTimeout = 10 * time.Second
)

// SessionOptions configures an isolated test session.
type SessionOptions struct {
	Prefix              string
	RepoRoot            string
	SkipGit             bool
	PreserveUserProfile bool
	KeepOnFailure       bool
	WatchDirs           []string
	ExtraEnv            map[string]string
	EnvBlocklist        []string
}

// Session manages an isolated temporary lease directory, per-variable sentinel homes,
// empty CWD, and pre/post zero-pollution verification.
type Session struct {
	RootDir       string
	DataDir       string
	TempDir       string
	LogsDir       string
	EvidenceDir   string
	EmptyCWD      string
	Sentinels     map[string]string
	RepoRoot      string
	KeepOnFailure bool

	failed          bool
	skipGit         bool
	gitBefore       string
	watchBefore     map[string]map[string]string
	extraEnv        map[string]string
	envBlocklist    []string
	preserveProfile bool
}

var sentinelKeys = map[string]string{
	"HOME":            "home",
	"XDG_CONFIG_HOME": "xdg-config",
	"XDG_DATA_HOME":   "xdg-data",
	"XDG_CACHE_HOME":  "xdg-cache",
	"APPDATA":         "appdata",
	"LOCALAPPDATA":    "localappdata",
	"USERPROFILE":     "userprofile",
}

// NewSession allocates an isolated temporary lease workspace and captures baseline snapshots.
func NewSession(opts SessionOptions) (*Session, error) {
	prefix := strings.TrimSpace(opts.Prefix)
	if prefix == "" {
		prefix = "eucli-inst"
	}
	rawRoot, err := os.MkdirTemp("", prefix+"-*")
	if err != nil {
		return nil, fmt.Errorf("创建隔离会话目录失败: %w", err)
	}
	rootDir, err := toolutil.CanonicalPath(rawRoot)
	if err != nil {
		_ = os.RemoveAll(rawRoot)
		return nil, err
	}

	sess := &Session{
		RootDir:         rootDir,
		DataDir:         filepath.Join(rootDir, "data"),
		TempDir:         filepath.Join(rootDir, "temp"),
		LogsDir:         filepath.Join(rootDir, "logs"),
		EvidenceDir:     filepath.Join(rootDir, "evidence"),
		EmptyCWD:        filepath.Join(rootDir, "cwd"),
		Sentinels:       make(map[string]string, len(sentinelKeys)),
		KeepOnFailure:   opts.KeepOnFailure,
		skipGit:         opts.SkipGit,
		watchBefore:     make(map[string]map[string]string, len(opts.WatchDirs)),
		extraEnv:        opts.ExtraEnv,
		envBlocklist:    opts.EnvBlocklist,
		preserveProfile: opts.PreserveUserProfile,
	}

	if err := sess.createDirs(); err != nil {
		_ = toolutil.RemoveAllWithRetry(rootDir)
		return nil, err
	}
	if err := sess.captureBaselines(opts.RepoRoot, opts.WatchDirs); err != nil {
		_ = toolutil.RemoveAllWithRetry(rootDir)
		return nil, err
	}
	return sess, nil
}

func (s *Session) createDirs() error {
	baseDirs := []string{s.DataDir, s.TempDir, s.LogsDir, s.EvidenceDir, s.EmptyCWD}
	for _, d := range baseDirs {
		if err := os.MkdirAll(d, 0o755); err != nil {
			return fmt.Errorf("创建会话子目录 %q 失败: %w", d, err)
		}
	}
	sentinelRoot := filepath.Join(s.RootDir, "sentinel")
	for envKey, sub := range sentinelKeys {
		if envKey == "USERPROFILE" && s.preserveProfile {
			continue
		}
		dir := filepath.Join(sentinelRoot, sub)
		if err := os.MkdirAll(dir, 0o755); err != nil {
			return fmt.Errorf("创建哨兵目录 %q 失败: %w", dir, err)
		}
		s.Sentinels[envKey] = dir
	}
	return nil
}

func (s *Session) captureBaselines(repoRoot string, watchDirs []string) error {
	if strings.TrimSpace(repoRoot) == "" {
		return nil
	}
	canonRepo, err := toolutil.CanonicalPath(repoRoot)
	if err != nil {
		return err
	}
	s.RepoRoot = canonRepo

	if !s.skipGit {
		gitSnap, gerr := CaptureGitStatus(canonRepo)
		if gerr != nil {
			return gerr
		}
		s.gitBefore = gitSnap
	}
	for _, rel := range watchDirs {
		absDir := filepath.Join(canonRepo, rel)
		fp, ferr := toolutil.DirFingerprint(absDir)
		if ferr != nil {
			return ferr
		}
		s.watchBefore[rel] = fp
	}
	return nil
}

// MarkFailed records that the test failed; when KeepOnFailure is true Close preserves RootDir.
func (s *Session) MarkFailed() {
	s.failed = true
}

// IsolatedEnv builds a clean, deduplicated process environment pointing all home/temp/proxy
// variables into the isolated session workspace.
func (s *Session) IsolatedEnv(extra map[string]string) []string {
	overrides := map[string]string{
		"TMP":                 s.TempDir,
		"TEMP":                s.TempDir,
		"TMPDIR":              s.TempDir,
		"GOTMPDIR":            s.TempDir,
		"GOTELEMETRY":         "off",
		"NO_PROXY":            "127.0.0.1,localhost",
		"GIT_TERMINAL_PROMPT": "0",
		"GIT_CONFIG_COUNT":    "2",
		"GIT_CONFIG_KEY_0":    "http.proxy",
		"GIT_CONFIG_VALUE_0":  "",
		"GIT_CONFIG_KEY_1":    "https.proxy",
		"GIT_CONFIG_VALUE_1":  "",
	}
	if runtime.GOOS != "windows" {
		overrides["no_proxy"] = "127.0.0.1,localhost"
	}
	for k, dir := range s.Sentinels {
		overrides[k] = dir
	}
	if runtime.GOOS == "windows" {
		overrides["GIT_CONFIG_COUNT"] = "3"
		overrides["GIT_CONFIG_KEY_2"] = "http.sslBackend"
		overrides["GIT_CONFIG_VALUE_2"] = "openssl"
	}
	for k, v := range s.extraEnv {
		overrides[k] = v
	}
	for k, v := range extra {
		overrides[k] = v
	}
	return toolutil.MergeEnv(os.Environ(), overrides, s.envBlocklist)
}

// VerifyZeroPollution asserts that:
// 1. EmptyCWD received zero writes;
// 2. Every sentinel home/config/cache/appdata dir remains empty;
// 3. Git working tree status (if enabled) matches baseline;
// 4. Every watched forbidden repo directory matches its baseline fingerprint.
func (s *Session) VerifyZeroPollution() error {
	var violations []string

	if entries, err := os.ReadDir(s.EmptyCWD); err != nil {
		violations = append(violations, fmt.Sprintf("无法读取空 CWD %q: %v", s.EmptyCWD, err))
	} else if len(entries) > 0 {
		violations = append(violations, fmt.Sprintf("检测到 CWD 污染（写入了 %d 个条目，首个: %s）", len(entries), entries[0].Name()))
	}

	keys := make([]string, 0, len(s.Sentinels))
	for k := range s.Sentinels {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	for _, k := range keys {
		dir := s.Sentinels[k]
		entries, err := os.ReadDir(dir)
		if err != nil {
			violations = append(violations, fmt.Sprintf("无法读取哨兵目录 %s (%q): %v", k, dir, err))
			continue
		}
		if len(entries) > 0 {
			violations = append(violations, fmt.Sprintf("检测到哨兵目录 %s 越界写入（%d 个条目，首个: %s）", k, len(entries), entries[0].Name()))
		}
	}

	if s.RepoRoot != "" && !s.skipGit {
		after, err := CaptureGitStatus(s.RepoRoot)
		if err != nil {
			violations = append(violations, fmt.Sprintf("无法核对 git status: %v", err))
		} else if after != s.gitBefore {
			violations = append(violations, "检测到源码仓 git status 发生变化（存在运行污染）")
		}
	}

	for rel, before := range s.watchBefore {
		absDir := filepath.Join(s.RepoRoot, rel)
		after, err := toolutil.DirFingerprint(absDir)
		if err != nil {
			violations = append(violations, fmt.Sprintf("无法核对受保护目录 %q: %v", rel, err))
			continue
		}
		if diffs := toolutil.DiffFingerprints(before, after); len(diffs) > 0 {
			violations = append(violations, fmt.Sprintf("受保护目录 %q 发生污染: %s", rel, strings.Join(diffs, "; ")))
		}
	}

	if len(violations) > 0 {
		return fmt.Errorf("零污染校验失败:\n- %s", strings.Join(violations, "\n- "))
	}
	return nil
}

// Close removes the isolated lease workspace unless KeepOnFailure is set and MarkFailed was called.
func (s *Session) Close() error {
	if s.failed && s.KeepOnFailure {
		return nil
	}
	return toolutil.RemoveAllWithRetry(s.RootDir)
}

// CaptureGitStatus returns a stable snapshot of tracked, untracked, and ignored files.
func CaptureGitStatus(repoRoot string) (string, error) {
	ctx, cancel := context.WithTimeout(context.Background(), defaultGitStatusTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, "git", "-C", repoRoot, "--no-optional-locks", "status", "--porcelain=v1", "--untracked-files=all", "--ignored=matching")
	out, err := cmd.CombinedOutput()
	if err != nil {
		return "", fmt.Errorf("git status 失败: %w (%s)", err, strings.TrimSpace(string(out)))
	}
	return strings.ReplaceAll(string(out), "\r\n", "\n"), nil
}
