//go:build windows

package actionrunner

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os/exec"
	"strconv"
	"syscall"
	"time"
)

const winCancelTaskkillTimeout = 5 * time.Second

func executeWindowsRawAction(ctx context.Context, workDir, exe, rawCmdLine string, env []string, stdout, stderr io.Writer) int {
	cmd := exec.CommandContext(ctx, exe)
	cmd.Dir = workDir
	cmd.Stdout = stdout
	cmd.Stderr = stderr
	cmd.Env = env
	cmd.SysProcAttr = &syscall.SysProcAttr{CmdLine: rawCmdLine}
	cmd.Cancel = func() error {
		if cmd.Process == nil {
			return nil
		}
		kctx, cancel := context.WithTimeout(context.Background(), winCancelTaskkillTimeout)
		defer cancel()
		return exec.CommandContext(kctx, "taskkill", "/PID", strconv.Itoa(cmd.Process.Pid), "/T", "/F").Run()
	}

	err := cmd.Run()
	if err == nil {
		return 0
	}
	var exitErr *exec.ExitError
	if errors.As(err, &exitErr) {
		return exitErr.ExitCode()
	}
	_, _ = fmt.Fprintf(stderr, "[run-actions] 动作执行失败: %v\n", err)
	return 1
}
