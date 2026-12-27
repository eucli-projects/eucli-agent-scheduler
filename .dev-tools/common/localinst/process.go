package localinst

import (
	"context"
	"fmt"
	"io"
	"os/exec"
	"sync"
	"time"
)

const (
	// DefaultShutdownGraceTimeout is the grace window before hard-killing a process tree.
	DefaultShutdownGraceTimeout = 2 * time.Second
	defaultCaptureLimitBytes    = 256 * 1024
)

// ManagedProcessOptions configures a process whose entire descendant tree is tracked and killable.
type ManagedProcessOptions struct {
	Command        string
	Args           []string
	WorkDir        string
	Env            []string
	Stdout         io.Writer
	Stderr         io.Writer
	MaxOutputBytes int
	IdleTimeout    time.Duration
}

// ManagedProcess wraps an executing child process with bounded capture and idempotent whole-tree cleanup.
type ManagedProcess struct {
	cmd      *exec.Cmd
	output   *BoundedBuffer
	watchdog *ActivityWatchdog
	wdErr    func() error
	done     chan struct{}
	waitErr  error
	termOnce sync.Once
	termErr  error
	platform *platformHandle
}

type pingWriter struct {
	dst io.Writer
	wd  *ActivityWatchdog
}

func (p *pingWriter) Write(b []byte) (int, error) {
	if p.wd != nil && len(b) > 0 {
		p.wd.Ping()
	}
	return p.dst.Write(b)
}

// StartManagedProcess launches a child attached to an OS process-tree container (Win32 JobObject / Unix PGID).
// Context cancellation or ActivityWatchdog expiry immediately terminates the entire descendant tree.
func StartManagedProcess(parent context.Context, opts ManagedProcessOptions) (*ManagedProcess, error) {
	ctx, wd, wdErr := StartActivityWatchdog(parent, "managed-process:"+opts.Command, opts.IdleTimeout)
	cmd := exec.CommandContext(ctx, opts.Command, opts.Args...)
	cmd.Dir = opts.WorkDir
	if len(opts.Env) > 0 {
		cmd.Env = opts.Env
	}

	limit := opts.MaxOutputBytes
	if limit <= 0 {
		limit = defaultCaptureLimitBytes
	}
	buf := NewBoundedBuffer(limit)
	var stdoutDst io.Writer = buf
	if opts.Stdout != nil {
		stdoutDst = io.MultiWriter(buf, opts.Stdout)
	}
	var stderrDst io.Writer = buf
	if opts.Stderr != nil {
		stderrDst = io.MultiWriter(buf, opts.Stderr)
	}
	cmd.Stdout = &pingWriter{dst: stdoutDst, wd: wd}
	cmd.Stderr = &pingWriter{dst: stderrDst, wd: wd}

	handle, err := preparePlatformProcess(cmd)
	if err != nil {
		wd.Stop()
		return nil, err
	}
	if err := cmd.Start(); err != nil {
		handle.cleanup()
		wd.Stop()
		return nil, fmt.Errorf("启动受管子进程 %q 失败: %w", opts.Command, err)
	}
	if err := attachPlatformProcess(handle, cmd); err != nil {
		_ = terminatePlatformTree(handle, cmd, nil, DefaultShutdownGraceTimeout)
		handle.cleanup()
		wd.Stop()
		return nil, err
	}

	mp := &ManagedProcess{
		cmd:      cmd,
		output:   buf,
		watchdog: wd,
		wdErr:    wdErr,
		done:     make(chan struct{}),
		platform: handle,
	}

	// Watch ctx cancellation / idle watchdog so entire descendant tree (not just direct PID) dies immediately.
	go func() {
		select {
		case <-ctx.Done():
			_ = mp.TerminateTree(DefaultShutdownGraceTimeout)
		case <-mp.done:
		}
	}()

	go func() {
		mp.waitErr = cmd.Wait()
		wd.Stop()
		mp.platform.cleanup()
		close(mp.done)
	}()
	return mp, nil
}

// Output returns bounded captured stdout+stderr text.
func (m *ManagedProcess) Output() string {
	return m.output.String()
}

// PID returns the root child PID (or 0 if unavailable).
func (m *ManagedProcess) PID() int {
	if m.cmd == nil || m.cmd.Process == nil {
		return 0
	}
	return m.cmd.Process.Pid
}

// Wait blocks until the managed process exits and releases OS handles.
func (m *ManagedProcess) Wait() error {
	<-m.done
	if werr := m.wdErr(); werr != nil {
		return werr
	}
	return m.waitErr
}

// TerminateTree idempotently stops the root process AND all descendant grandchildren.
func (m *ManagedProcess) TerminateTree(grace time.Duration) error {
	if grace <= 0 {
		grace = DefaultShutdownGraceTimeout
	}
	m.termOnce.Do(func() {
		m.watchdog.Stop()
		select {
		case <-m.done:
			m.platform.cleanup()
			return
		default:
		}
		m.termErr = terminatePlatformTree(m.platform, m.cmd, m.done, grace)
		select {
		case <-m.done:
		case <-time.After(grace):
		}
		m.platform.cleanup()
	})
	return m.termErr
}
