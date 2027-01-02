package ciroute

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

const (
	// ExitOK indicates CI run passed.
	ExitOK = 0
	// ExitFailed indicates CI run failed or runtime error occurred.
	ExitFailed = 1
	// ExitBlocked indicates preflight guard blocked routing or CLI usage error.
	ExitBlocked = 2

	defaultWorkflowName = "ci.yml"
	defaultPollInterval = 30
	minPollInterval     = 10
	initialQueueWait    = 3 * time.Second
	dispatchPollStep    = 5 * time.Second
	dispatchTimeout     = 45 * time.Second
	failedLogMaxLines   = 80
)

// Options configures a cloud CI routing request.
type Options struct {
	Action      string
	LocalAction string
	Workflow    string
	IntervalSec int
	ForceRerun  bool
}

// WorkflowRun mirrors the JSON subset returned by `gh run list`.
type WorkflowRun struct {
	DatabaseID int64  `json:"databaseId"`
	HeadSHA    string `json:"headSha"`
	Status     string `json:"status"`
	Conclusion string `json:"conclusion"`
	URL        string `json:"url"`
	Event      string `json:"event"`
}

// CommandResult captures stdout/stderr/exit code of a helper command.
type CommandResult struct {
	Stdout   string
	Stderr   string
	ExitCode int
}

// CommandRunner abstracts process execution for deterministic unit tests.
type CommandRunner interface {
	Capture(ctx context.Context, dir string, name string, args ...string) (CommandResult, error)
	Stream(ctx context.Context, dir string, stdout, stderr io.Writer, name string, args ...string) (int, error)
	LookPath(name string) (string, error)
}

type execRunner struct{}

func (execRunner) Capture(ctx context.Context, dir string, name string, args ...string) (CommandResult, error) {
	cmd := exec.CommandContext(ctx, name, args...)
	cmd.Dir = dir
	var outBuf, errBuf bytes.Buffer
	cmd.Stdout = &outBuf
	cmd.Stderr = &errBuf
	err := cmd.Run()
	res := CommandResult{Stdout: outBuf.String(), Stderr: errBuf.String()}
	if err == nil {
		return res, nil
	}
	var exitErr *exec.ExitError
	if errors.As(err, &exitErr) {
		res.ExitCode = exitErr.ExitCode()
		return res, nil
	}
	return res, err
}

func (execRunner) Stream(ctx context.Context, dir string, stdout, stderr io.Writer, name string, args ...string) (int, error) {
	cmd := exec.CommandContext(ctx, name, args...)
	cmd.Dir = dir
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	err := cmd.Run()
	if err == nil {
		return 0, nil
	}
	var exitErr *exec.ExitError
	if errors.As(err, &exitErr) {
		return exitErr.ExitCode(), nil
	}
	return 1, err
}

func (execRunner) LookPath(name string) (string, error) {
	return exec.LookPath(name)
}

// Router orchestrates preflight checks, run discovery/dispatch, and low-frequency watching.
type Router struct {
	Root          string
	Stdout        io.Writer
	Stderr        io.Writer
	Runner        CommandRunner
	Getenv        func(string) string
	Wait          func(context.Context, time.Duration) error
	Now           func() time.Time
	OnRunComplete func(ctx context.Context, runID int64)
}

// NewRouter constructs a production Router using OS processes and wall clock.
func NewRouter(root string, stdout, stderr io.Writer) *Router {
	return &Router{
		Root:   root,
		Stdout: stdout,
		Stderr: stderr,
		Runner: execRunner{},
		Getenv: os.Getenv,
		Wait:   toolutil.WaitContext,
		Now:    time.Now,
	}
}

func normalizeOptions(opts Options) Options {
	if strings.TrimSpace(opts.Action) == "" {
		opts.Action = "verify-all"
	}
	if strings.TrimSpace(opts.LocalAction) == "" {
		opts.LocalAction = opts.Action + "-local"
	}
	if strings.TrimSpace(opts.Workflow) == "" {
		opts.Workflow = defaultWorkflowName
	}
	if opts.IntervalSec <= 0 {
		opts.IntervalSec = defaultPollInterval
	} else if opts.IntervalSec < minPollInterval {
		opts.IntervalSec = minPollInterval
	}
	return opts
}

// Run executes the full cloud routing lifecycle and returns an exit code (0/1/2).
func (r *Router) Run(ctx context.Context, rawOpts Options) int {
	opts := normalizeOptions(rawOpts)
	if r.isInsideCI() {
		_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 检测到当前已处于云端 CI 环境，禁止递归路由；请直接调用 %s\n", opts.LocalAction)
		return ExitBlocked
	}
	branch, sha, code := r.preflightGit(ctx, opts)
	if code != ExitOK {
		return code
	}
	if _, err := r.Runner.LookPath("gh"); err != nil {
		_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 未找到 gh CLI，无法路由云端 CI；离线本机请运行 %s\n", opts.LocalAction)
		return ExitBlocked
	}

	runs, err := r.listMatchingRuns(ctx, opts.Workflow, branch, sha)
	if err != nil {
		_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 查询云端 CI 记录失败: %v\n", err)
		return ExitFailed
	}

	if !opts.ForceRerun && len(runs) == 0 {
		if werr := r.Wait(ctx, initialQueueWait); werr != nil {
			_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 等待取消: %v\n", werr)
			return ExitFailed
		}
		runs, err = r.listMatchingRuns(ctx, opts.Workflow, branch, sha)
		if err != nil {
			_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 复查云端 CI 记录失败: %v\n", err)
			return ExitFailed
		}
	}

	if !opts.ForceRerun && len(runs) > 0 {
		return r.handleExistingRun(ctx, runs[0], opts)
	}
	return r.dispatchAndWatch(ctx, opts, branch, sha, runs)
}

func (r *Router) isInsideCI() bool {
	return strings.EqualFold(strings.TrimSpace(r.Getenv("GITHUB_ACTIONS")), "true") ||
		strings.EqualFold(strings.TrimSpace(r.Getenv("CI")), "true")
}

func (r *Router) preflightGit(ctx context.Context, opts Options) (string, string, int) {
	statusRes, err := r.Runner.Capture(ctx, r.Root, "git", "--no-optional-locks", "status", "--porcelain=v1", "--untracked-files=all")
	if err != nil || statusRes.ExitCode != 0 {
		_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 无法检查 git 工作区状态（离线请改用 %s）\n", opts.LocalAction)
		return "", "", ExitBlocked
	}
	if strings.TrimSpace(statusRes.Stdout) != "" {
		_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 工作区存在未提交改动，拒绝自动提交或推送；请先提交推送，或离线运行 %s\n", opts.LocalAction)
		return "", "", ExitBlocked
	}

	branchRes, err := r.Runner.Capture(ctx, r.Root, "git", "symbolic-ref", "--short", "-q", "HEAD")
	if err != nil || branchRes.ExitCode != 0 || strings.TrimSpace(branchRes.Stdout) == "" {
		_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 当前处于游离 HEAD 状态，无法路由云端分支；请切回具名分支或运行 %s\n", opts.LocalAction)
		return "", "", ExitBlocked
	}
	branch := strings.TrimSpace(branchRes.Stdout)

	headRes, err := r.Runner.Capture(ctx, r.Root, "git", "rev-parse", "HEAD")
	if err != nil || headRes.ExitCode != 0 {
		_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 无法读取本地 HEAD SHA\n")
		return "", "", ExitBlocked
	}
	localSHA := strings.TrimSpace(headRes.Stdout)

	remoteRef := "refs/heads/" + branch
	lsRes, err := r.Runner.Capture(ctx, r.Root, "git", "ls-remote", "--heads", "origin", remoteRef)
	if err != nil || lsRes.ExitCode != 0 {
		_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 无法访问远端 origin（离线请运行 %s）\n", opts.LocalAction)
		return "", "", ExitBlocked
	}
	remoteSHA := parseLsRemoteSHA(lsRes.Stdout, remoteRef)
	if remoteSHA == "" {
		_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 分支 %q 尚未推送至 origin，请先运行: git push -u origin %s（或离线运行 %s）\n", branch, branch, opts.LocalAction)
		return "", "", ExitBlocked
	}
	if remoteSHA != localSHA {
		_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 本地提交与 origin/%s 不一致，请先运行: git push origin %s（或离线运行 %s）\n", branch, branch, opts.LocalAction)
		return "", "", ExitBlocked
	}
	return branch, localSHA, ExitOK
}

func parseLsRemoteSHA(output, expectedRef string) string {
	for _, line := range strings.Split(strings.ReplaceAll(output, "\r\n", "\n"), "\n") {
		fields := strings.Fields(line)
		if len(fields) >= 2 && fields[1] == expectedRef {
			return fields[0]
		}
	}
	return ""
}

func (r *Router) listMatchingRuns(ctx context.Context, workflow, branch, sha string) ([]WorkflowRun, error) {
	res, err := r.Runner.Capture(ctx, r.Root, "gh", "run", "list",
		"--workflow", workflow,
		"--branch", branch,
		"--limit", "10",
		"--json", "databaseId,headSha,status,conclusion,url,event")
	if err != nil {
		return nil, err
	}
	if res.ExitCode != 0 {
		return nil, fmt.Errorf("gh run list 退出码 %d: %s", res.ExitCode, strings.TrimSpace(res.Stderr))
	}
	var all []WorkflowRun
	if strings.TrimSpace(res.Stdout) == "" {
		return nil, nil
	}
	if err := json.Unmarshal([]byte(res.Stdout), &all); err != nil {
		return nil, fmt.Errorf("解析 gh run list JSON 失败: %w", err)
	}
	var matched []WorkflowRun
	for _, item := range all {
		if item.HeadSHA == sha {
			matched = append(matched, item)
		}
	}
	return matched, nil
}

func (r *Router) handleExistingRun(ctx context.Context, run WorkflowRun, opts Options) int {
	if strings.EqualFold(run.Status, "completed") {
		_, _ = r.Runner.Stream(ctx, r.Root, r.Stdout, r.Stderr, "gh", "run", "view", strconv.FormatInt(run.DatabaseID, 10))
		r.notifyRunComplete(ctx, run.DatabaseID)
		if strings.EqualFold(run.Conclusion, "success") {
			return ExitOK
		}
		r.printFailedLogTail(ctx, run.DatabaseID)
		return ExitFailed
	}
	return r.watchRun(ctx, run.DatabaseID, opts.IntervalSec)
}

func (r *Router) dispatchAndWatch(ctx context.Context, opts Options, branch, sha string, existing []WorkflowRun) int {
	excludeIDs := make(map[int64]bool, len(existing))
	for _, item := range existing {
		excludeIDs[item.DatabaseID] = true
	}
	dispRes, err := r.Runner.Capture(ctx, r.Root, "gh", "workflow", "run", opts.Workflow, "--ref", branch)
	if err != nil || dispRes.ExitCode != 0 {
		_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 触发云端工作流 %q 失败: %s\n", opts.Workflow, strings.TrimSpace(dispRes.Stderr))
		return ExitFailed
	}

	deadline := r.Now().Add(dispatchTimeout)
	for {
		runs, lerr := r.listMatchingRuns(ctx, opts.Workflow, branch, sha)
		if lerr == nil {
			for _, candidate := range runs {
				if !excludeIDs[candidate.DatabaseID] {
					return r.watchRun(ctx, candidate.DatabaseID, opts.IntervalSec)
				}
			}
		}
		if !r.Now().Before(deadline) {
			_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 触发工作流后 %s 内未发现新任务\n", dispatchTimeout)
			return ExitFailed
		}
		if werr := r.Wait(ctx, dispatchPollStep); werr != nil {
			_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 轮询取消: %v\n", werr)
			return ExitFailed
		}
	}
}

func (r *Router) watchRun(ctx context.Context, runID int64, intervalSec int) int {
	idStr := strconv.FormatInt(runID, 10)
	code, err := r.Runner.Stream(ctx, r.Root, r.Stdout, r.Stderr,
		"gh", "run", "watch", idStr, "--interval", strconv.Itoa(intervalSec), "--exit-status")
	if ctx.Err() == nil && err == nil {
		r.notifyRunComplete(ctx, runID)
	}
	if err == nil && code == 0 {
		return ExitOK
	}
	r.printFailedLogTail(ctx, runID)
	return ExitFailed
}

func (r *Router) notifyRunComplete(ctx context.Context, runID int64) {
	if r.OnRunComplete != nil && runID > 0 {
		r.OnRunComplete(ctx, runID)
	}
}

func (r *Router) printFailedLogTail(ctx context.Context, runID int64) {
	res, err := r.Runner.Capture(ctx, r.Root, "gh", "run", "view", strconv.FormatInt(runID, 10), "--log-failed")
	if err != nil {
		return
	}
	normalized := strings.TrimSpace(strings.ReplaceAll(res.Stdout, "\r\n", "\n"))
	if normalized == "" {
		return
	}
	lines := strings.Split(normalized, "\n")
	if len(lines) > failedLogMaxLines {
		lines = lines[len(lines)-failedLogMaxLines:]
	}
	_, _ = fmt.Fprintf(r.Stderr, "[ci-route] 失败日志末尾（最多 %d 行）:\n%s\n", failedLogMaxLines, strings.Join(lines, "\n"))
}
