package actionrunner

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"

	"eucli-test-base-devtools/common/localinst"
	"eucli-test-base-devtools/common/toolutil"
)

const (
	// StackEnvVar tracks nested action invocations to block cycles and runaway recursion.
	StackEnvVar = "EUCLI_RUN_ACTION_STACK"
	// MaxStackDepth caps nested composite action depth.
	MaxStackDepth = 16
	// ExitUsage signals CLI usage, cycle, or missing action errors.
	ExitUsage = 2
)

// Manifest represents parsed actions from eucli-run.json.
type Manifest struct {
	Actions map[string]string
}

type rawManifest struct {
	Actions map[string]json.RawMessage `json:"actions"`
}

type actionObject struct {
	Command string `json:"command"`
}

// LoadManifest reads and validates eucli-run.json, accepting both string and {command} entries.
func LoadManifest(path string) (Manifest, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return Manifest{}, fmt.Errorf("无法读取动作清单 %q: %w", path, err)
	}
	var parsed rawManifest
	if err := json.Unmarshal(raw, &parsed); err != nil {
		return Manifest{}, fmt.Errorf("解析动作清单 %q 失败: %w", path, err)
	}
	if len(parsed.Actions) == 0 {
		return Manifest{}, fmt.Errorf("动作清单 %q 缺少 actions 定义", path)
	}

	actions := make(map[string]string, len(parsed.Actions))
	for name, val := range parsed.Actions {
		cmd, perr := parseActionEntry(name, val)
		if perr != nil {
			return Manifest{}, perr
		}
		actions[name] = cmd
	}
	return Manifest{Actions: actions}, nil
}

func parseActionEntry(name string, raw json.RawMessage) (string, error) {
	var asStr string
	if err := json.Unmarshal(raw, &asStr); err == nil {
		if strings.TrimSpace(asStr) == "" {
			return "", fmt.Errorf("动作 %q 命令为空", name)
		}
		return asStr, nil
	}
	var asObj actionObject
	if err := json.Unmarshal(raw, &asObj); err == nil {
		if strings.TrimSpace(asObj.Command) == "" {
			return "", fmt.Errorf("动作对象 %q 缺少非空 command 字段", name)
		}
		return asObj.Command, nil
	}
	return "", fmt.Errorf("动作 %q 格式非法（须为非空字符串或含 command 字段的对象）", name)
}

// RunOptions configures action execution.
type RunOptions struct {
	RootDir      string
	ManifestPath string
	ActionNames  []string
	ListOnly     bool
	Parallel     bool
	MaxJobs      int
	Stdout       io.Writer
	Stderr       io.Writer
}

// Run executes ActionNames defined in eucli-run.json sequentially (default) or
// with bounded concurrency when Parallel is enabled, failing fast on first non-zero exit.
func Run(ctx context.Context, opts RunOptions) int {
	stdout, stderr := normalizeStreams(opts.Stdout, opts.Stderr)
	if err := validateRunOptions(opts); err != nil {
		_, _ = fmt.Fprintf(stderr, "[run-actions] %v\n", err)
		return ExitUsage
	}

	absRoot, manifest, err := resolveRootAndManifest(opts)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[run-actions] %v\n", err)
		return ExitUsage
	}
	if opts.ListOnly {
		printActionList(stdout, manifest)
		return 0
	}
	if len(opts.ActionNames) == 0 {
		_, _ = fmt.Fprintf(stderr, "[run-actions] 请指定至少一个动作名（或使用 --list 查看全部动作）\n")
		return ExitUsage
	}

	tasks, err := planActions(manifest, parseStack(os.Getenv(StackEnvVar)), opts.ActionNames)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[run-actions] %v\n", err)
		return ExitUsage
	}

	if opts.Parallel {
		return runParallel(ctx, absRoot, tasks, opts.MaxJobs, stdout, stderr)
	}
	return runSequential(ctx, absRoot, tasks, stdout, stderr)
}

func normalizeStreams(stdout, stderr io.Writer) (io.Writer, io.Writer) {
	if stdout == nil {
		stdout = os.Stdout
	}
	if stderr == nil {
		stderr = os.Stderr
	}
	return stdout, stderr
}

func validateRunOptions(opts RunOptions) error {
	if opts.MaxJobs < 0 {
		return fmt.Errorf("--max-jobs 不能为负数: %d", opts.MaxJobs)
	}
	if !opts.Parallel && opts.MaxJobs > 0 {
		return fmt.Errorf("--max-jobs 仅可与 --parallel 搭配使用")
	}
	return nil
}

func resolveRootAndManifest(opts RunOptions) (string, Manifest, error) {
	root := opts.RootDir
	if strings.TrimSpace(root) == "" {
		root = "."
	}
	absRoot, err := filepath.Abs(root)
	if err != nil {
		return "", Manifest{}, fmt.Errorf("无法解析根目录: %w", err)
	}
	manifestPath := opts.ManifestPath
	if strings.TrimSpace(manifestPath) == "" {
		manifestPath = filepath.Join(absRoot, "eucli-run.json")
	}
	manifest, err := LoadManifest(manifestPath)
	if err != nil {
		return "", Manifest{}, err
	}
	return absRoot, manifest, nil
}

func printActionList(stdout io.Writer, manifest Manifest) {
	names := make([]string, 0, len(manifest.Actions))
	for k := range manifest.Actions {
		names = append(names, k)
	}
	sort.Strings(names)
	for _, n := range names {
		_, _ = fmt.Fprintf(stdout, "%s\t%s\n", n, manifest.Actions[n])
	}
}

func runSequential(ctx context.Context, absRoot string, tasks []plannedAction, stdout, stderr io.Writer) int {
	for _, task := range tasks {
		_, _ = fmt.Fprintf(stdout, "[run-actions] START %s\n", task.name)
		code := executeShellAction(ctx, absRoot, task.cmd, task.nextStack, stdout, stderr)
		if code != 0 {
			_, _ = fmt.Fprintf(stderr, "[run-actions] FAIL %s (exit=%d)\n", task.name, code)
			return code
		}
		_, _ = fmt.Fprintf(stdout, "[run-actions] PASS %s\n", task.name)
	}
	return 0
}

func parseStack(raw string) []string {
	if strings.TrimSpace(raw) == "" {
		return nil
	}
	parts := strings.Split(raw, ",")
	out := make([]string, 0, len(parts))
	for _, p := range parts {
		if t := strings.TrimSpace(p); t != "" {
			out = append(out, t)
		}
	}
	return out
}

func pushStack(stack []string, name string) (string, error) {
	for _, item := range stack {
		if item == name {
			return "", fmt.Errorf("检测到动作循环调用 (cycle): %s -> %s", strings.Join(stack, " -> "), name)
		}
	}
	if len(stack) >= MaxStackDepth {
		return "", fmt.Errorf("动作嵌套深度超过上限 %d: %s", MaxStackDepth, strings.Join(stack, " -> "))
	}
	next := append(append([]string(nil), stack...), name)
	return strings.Join(next, ","), nil
}

// ShellOptions configures a single cross-platform shell command execution.
type ShellOptions struct {
	WorkDir string
	Command string
	Env     []string
	Stdout  io.Writer
	Stderr  io.Writer
}

// RunShell executes a shell command cross-platform with process-tree cancellation
// and returns the process exit code (0 on success).
func RunShell(ctx context.Context, opts ShellOptions) int {
	stdout := opts.Stdout
	if stdout == nil {
		stdout = os.Stdout
	}
	stderr := opts.Stderr
	if stderr == nil {
		stderr = os.Stderr
	}
	env := opts.Env
	if len(env) == 0 {
		env = os.Environ()
	}

	exe, args, rawWinCmdLine := shellExecSpec(opts.Command)
	if rawWinCmdLine != "" {
		return executeWindowsRawAction(ctx, opts.WorkDir, exe, rawWinCmdLine, env, stdout, stderr)
	}
	mp, err := localinst.StartManagedProcess(ctx, localinst.ManagedProcessOptions{
		Command: exe,
		Args:    args,
		WorkDir: opts.WorkDir,
		Env:     env,
		Stdout:  stdout,
		Stderr:  stderr,
	})
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[run-actions] 启动动作失败: %v\n", err)
		return 1
	}
	err = mp.Wait()
	if err == nil {
		return 0
	}
	var exitErr *exec.ExitError
	if errors.As(err, &exitErr) {
		return exitErr.ExitCode()
	}
	_, _ = fmt.Fprintf(stderr, "[run-actions] 动作执行中断: %v\n", err)
	return 1
}

func executeShellAction(ctx context.Context, workDir, command, nextStack string, stdout, stderr io.Writer) int {
	env := toolutil.MergeEnv(os.Environ(), map[string]string{StackEnvVar: nextStack}, nil)
	return RunShell(ctx, ShellOptions{
		WorkDir: workDir,
		Command: command,
		Env:     env,
		Stdout:  stdout,
		Stderr:  stderr,
	})
}
