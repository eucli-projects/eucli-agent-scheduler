package actionrunner

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"runtime"
	"strings"
	"sync"
	"time"
)

// DefaultMaxJobs caps automatic parallel concurrency to avoid CPU/disk thrashing.
const DefaultMaxJobs = 4

type plannedAction struct {
	name      string
	cmd       string
	nextStack string
}

func planActions(manifest Manifest, baseStack []string, names []string) ([]plannedAction, error) {
	tasks := make([]plannedAction, 0, len(names))
	for _, actionName := range names {
		cmdStr, ok := manifest.Actions[actionName]
		if !ok {
			return nil, fmt.Errorf("未知动作 %q（使用 --list 查看可用动作）", actionName)
		}
		nextStack, err := pushStack(baseStack, actionName)
		if err != nil {
			return nil, err
		}
		tasks = append(tasks, plannedAction{
			name:      actionName,
			cmd:       cmdStr,
			nextStack: nextStack,
		})
	}
	return tasks, nil
}

func resolveParallelLimit(maxJobs int, taskCount int) int {
	limit := maxJobs
	if limit <= 0 {
		limit = runtime.GOMAXPROCS(0)
		if limit < 1 {
			limit = 1
		}
		if limit > DefaultMaxJobs {
			limit = DefaultMaxJobs
		}
	}
	if limit > taskCount {
		limit = taskCount
	}
	return limit
}

type parallelCoordinator struct {
	mu            sync.Mutex
	failed        bool
	firstFailCode int
	stdout        io.Writer
	stderr        io.Writer
	cancel        context.CancelFunc
}

func (c *parallelCoordinator) recordResult(name string, code int, elapsed time.Duration, outBytes, errBytes []byte) {
	c.mu.Lock()
	defer c.mu.Unlock()

	ms := elapsed.Round(time.Millisecond)
	if code == 0 {
		_, _ = fmt.Fprintf(c.stdout, "[run-actions] PASS %s (%s)\n", name, ms)
		writeNonEmptyBlock(c.stdout, outBytes)
		writeNonEmptyBlock(c.stderr, errBytes)
		return
	}

	if c.failed {
		_, _ = fmt.Fprintf(c.stderr, "[run-actions] CANCELLED %s (%s)\n", name, ms)
		return
	}

	c.failed = true
	c.firstFailCode = code
	c.cancel()
	_, _ = fmt.Fprintf(c.stderr, "[run-actions] FAIL %s (exit=%d, %s)\n", name, code, ms)
	writeNonEmptyBlock(c.stdout, outBytes)
	writeNonEmptyBlock(c.stderr, errBytes)
}

func writeNonEmptyBlock(w io.Writer, data []byte) {
	if len(data) == 0 {
		return
	}
	_, _ = w.Write(data)
	if data[len(data)-1] != '\n' {
		_, _ = w.Write([]byte{'\n'})
	}
}

func runParallel(ctx context.Context, absRoot string, tasks []plannedAction, maxJobs int, stdout, stderr io.Writer) int {
	limit := resolveParallelLimit(maxJobs, len(tasks))
	names := make([]string, len(tasks))
	for i, task := range tasks {
		names[i] = task.name
	}
	_, _ = fmt.Fprintf(stdout, "[run-actions] PARALLEL START (%d actions, max-jobs=%d): %s\n", len(tasks), limit, strings.Join(names, ", "))

	runCtx, cancel := context.WithCancel(ctx)
	defer cancel()

	coord := &parallelCoordinator{
		stdout: stdout,
		stderr: stderr,
		cancel: cancel,
	}

	sem := make(chan struct{}, limit)
	var wg sync.WaitGroup

dispatch:
	for _, task := range tasks {
		if runCtx.Err() != nil {
			break dispatch
		}
		select {
		case sem <- struct{}{}:
		case <-runCtx.Done():
			break dispatch
		}
		if runCtx.Err() != nil {
			<-sem
			break dispatch
		}

		wg.Add(1)
		go func(t plannedAction) {
			defer wg.Done()
			defer func() { <-sem }()

			var outBuf, errBuf bytes.Buffer
			start := time.Now()
			code := executeShellAction(runCtx, absRoot, t.cmd, t.nextStack, &outBuf, &errBuf)
			coord.recordResult(t.name, code, time.Since(start), outBuf.Bytes(), errBuf.Bytes())
		}(task)
	}

	wg.Wait()
	if coord.failed {
		return coord.firstFailCode
	}
	if ctx.Err() != nil {
		return 1
	}
	return 0
}
