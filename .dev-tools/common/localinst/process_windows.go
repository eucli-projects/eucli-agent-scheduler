//go:build windows

package localinst

import (
	"context"
	"fmt"
	"os/exec"
	"strconv"
	"sync"
	"syscall"
	"time"
	"unsafe"
)

const (
	jobObjectExtendedLimitInformationClass = 9
	jobObjectLimitKillOnJobClose           = 0x00002000
	processTerminateAndSetQuota            = syscall.PROCESS_TERMINATE | 0x0100
	taskkillTimeout                        = 5 * time.Second
)

var (
	kernel32               = syscall.NewLazyDLL("kernel32.dll")
	procCreateJobObjectW   = kernel32.NewProc("CreateJobObjectW")
	procSetInfoJobObject   = kernel32.NewProc("SetInformationJobObject")
	procAssignProcessToJob = kernel32.NewProc("AssignProcessToJobObject")
	procTerminateJobObject = kernel32.NewProc("TerminateJobObject")
)

type jobObjectBasicLimitInformation struct {
	PerProcessUserTimeLimit int64
	PerJobUserTimeLimit     int64
	LimitFlags              uint32
	MinimumWorkingSetSize   uintptr
	MaximumWorkingSetSize   uintptr
	ActiveProcessLimit      uint32
	Affinity                uintptr
	PriorityClass           uint32
	SchedulingClass         uint32
}

type ioCounters struct {
	ReadOperationCount  uint64
	WriteOperationCount uint64
	OtherOperationCount uint64
	ReadTransferCount   uint64
	WriteTransferCount  uint64
	OtherTransferCount  uint64
}

type jobObjectExtendedLimitInformation struct {
	BasicLimitInformation jobObjectBasicLimitInformation
	IoInfo                ioCounters
	ProcessMemoryLimit    uintptr
	JobMemoryLimit        uintptr
	PeakProcessMemoryUsed uintptr
	PeakJobMemoryUsed     uintptr
}

type platformHandle struct {
	mu  sync.Mutex
	job syscall.Handle
}

func (h *platformHandle) cleanup() {
	if h == nil {
		return
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.job != 0 {
		_ = syscall.CloseHandle(h.job)
		h.job = 0
	}
}

func preparePlatformProcess(_ *exec.Cmd) (*platformHandle, error) {
	r1, _, err := procCreateJobObjectW.Call(0, 0)
	if r1 == 0 {
		return nil, fmt.Errorf("CreateJobObjectW 失败: %w", err)
	}
	job := syscall.Handle(r1)
	var info jobObjectExtendedLimitInformation
	info.BasicLimitInformation.LimitFlags = jobObjectLimitKillOnJobClose
	r2, _, setErr := procSetInfoJobObject.Call(
		uintptr(job),
		jobObjectExtendedLimitInformationClass,
		uintptr(unsafe.Pointer(&info)),
		unsafe.Sizeof(info),
	)
	if r2 == 0 {
		_ = syscall.CloseHandle(job)
		return nil, fmt.Errorf("SetInformationJobObject 失败: %w", setErr)
	}
	return &platformHandle{job: job}, nil
}

func attachPlatformProcess(h *platformHandle, cmd *exec.Cmd) error {
	if h == nil || cmd.Process == nil {
		return nil
	}
	h.mu.Lock()
	job := h.job
	h.mu.Unlock()
	if job == 0 {
		return nil
	}
	pHandle, err := syscall.OpenProcess(processTerminateAndSetQuota, false, uint32(cmd.Process.Pid))
	if err != nil {
		return nil
	}
	defer func() { _ = syscall.CloseHandle(pHandle) }()
	_, _, _ = procAssignProcessToJob.Call(uintptr(job), uintptr(pHandle))
	return nil
}

func terminatePlatformTree(h *platformHandle, cmd *exec.Cmd, _ <-chan struct{}, _ time.Duration) error {
	if h != nil {
		h.mu.Lock()
		job := h.job
		h.mu.Unlock()
		if job != 0 {
			_, _, _ = procTerminateJobObject.Call(uintptr(job), 1)
		}
	}
	if cmd != nil && cmd.Process != nil {
		ctx, cancel := context.WithTimeout(context.Background(), taskkillTimeout)
		defer cancel()
		tk := exec.CommandContext(ctx, "taskkill", "/PID", strconv.Itoa(cmd.Process.Pid), "/T", "/F")
		_ = tk.Run()
	}
	return nil
}
