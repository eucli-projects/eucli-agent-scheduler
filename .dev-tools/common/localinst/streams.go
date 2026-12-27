package localinst

import (
	"bytes"
	"context"
	"fmt"
	"sync"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

const (
	defaultTruncationMarker = "\n...[output truncated by resource-protection limit]\n"
)

// BoundedBuffer caps retained child process output bytes so oversized logs cannot OOM the runner.
type BoundedBuffer struct {
	mu        sync.Mutex
	maxBytes  int
	buf       bytes.Buffer
	truncated bool
	totalSeen int64
}

// NewBoundedBuffer creates a thread-safe capture buffer bounded to maxBytes.
func NewBoundedBuffer(maxBytes int) *BoundedBuffer {
	if maxBytes <= 0 {
		maxBytes = 256 * 1024
	}
	return &BoundedBuffer{maxBytes: maxBytes}
}

func (b *BoundedBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	b.totalSeen += int64(len(p))
	rem := b.maxBytes - b.buf.Len()
	if rem > 0 {
		if len(p) <= rem {
			_, _ = b.buf.Write(p)
		} else {
			_, _ = b.buf.Write(p[:rem])
			b.truncated = true
		}
	} else if len(p) > 0 {
		b.truncated = true
	}
	return len(p), nil
}

// Truncated reports whether any output bytes exceeded maxBytes.
func (b *BoundedBuffer) Truncated() bool {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.truncated
}

// String returns the captured text, appending an explicit truncation marker if truncated.
func (b *BoundedBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	if !b.truncated {
		return b.buf.String()
	}
	return b.buf.String() + fmt.Sprintf("%s(total_bytes=%d, kept=%d)", defaultTruncationMarker, b.totalSeen, b.buf.Len())
}

// LineRateLimiter caps high-frequency burst line emissions per second and in total.
type LineRateLimiter struct {
	mu           sync.Mutex
	maxPerSec    int
	maxTotal     int
	allowedTotal int
	droppedTotal int
	windowStart  time.Time
	windowCount  int
}

// NewLineRateLimiter limits forwarded lines to maxPerSec per second and maxTotal overall.
func NewLineRateLimiter(maxPerSec, maxTotal int) *LineRateLimiter {
	return &LineRateLimiter{
		maxPerSec:   maxPerSec,
		maxTotal:    maxTotal,
		windowStart: time.Now(),
	}
}

// AllowLine returns true if a line may be forwarded under current rate and total caps.
func (r *LineRateLimiter) AllowLine() bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.maxTotal > 0 && r.allowedTotal >= r.maxTotal {
		r.droppedTotal++
		return false
	}
	now := time.Now()
	if now.Sub(r.windowStart) >= time.Second {
		r.windowStart = now
		r.windowCount = 0
	}
	if r.maxPerSec > 0 && r.windowCount >= r.maxPerSec {
		r.droppedTotal++
		return false
	}
	r.windowCount++
	r.allowedTotal++
	return true
}

// Dropped returns the count of dropped burst lines.
func (r *LineRateLimiter) Dropped() int {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.droppedTotal
}

// ActivityWatchdog cancels a child context only if no progress/activity heartbeat arrives
// within idleTimeout (preferring liveness over killing healthy long tasks).
type ActivityWatchdog struct {
	idleTimeout time.Duration
	phase       string
	cancel      context.CancelFunc
	pingCh      chan struct{}
	stopCh      chan struct{}
	once        sync.Once
}

// StartActivityWatchdog derives a child context canceled on idle stall, returning the watchdog
// and a getter for any TimeoutError triggered.
func StartActivityWatchdog(parent context.Context, phase string, idleTimeout time.Duration) (context.Context, *ActivityWatchdog, func() error) {
	ctx, cancel := context.WithCancel(parent)
	w := &ActivityWatchdog{
		idleTimeout: idleTimeout,
		phase:       phase,
		cancel:      cancel,
		pingCh:      make(chan struct{}, 1),
		stopCh:      make(chan struct{}),
	}
	var errMu sync.Mutex
	var timeoutErr error

	if idleTimeout > 0 {
		go func() {
			start := time.Now()
			timer := time.NewTimer(idleTimeout)
			defer timer.Stop()
			for {
				select {
				case <-w.stopCh:
					return
				case <-parent.Done():
					return
				case <-w.pingCh:
					if !timer.Stop() {
						select {
						case <-timer.C:
						default:
						}
					}
					timer.Reset(idleTimeout)
				case <-timer.C:
					errMu.Lock()
					timeoutErr = &toolutil.TimeoutError{
						Phase:     phase,
						Threshold: idleTimeout,
						Elapsed:   time.Since(start),
					}
					errMu.Unlock()
					cancel()
					return
				}
			}
		}()
	}

	getErr := func() error {
		errMu.Lock()
		defer errMu.Unlock()
		return timeoutErr
	}
	return ctx, w, getErr
}

// Ping signals liveness/progress to reset the idle deadline.
func (w *ActivityWatchdog) Ping() {
	select {
	case w.pingCh <- struct{}{}:
	default:
	}
}

// Stop shuts down the watchdog goroutine and cancels its derived context cleanly.
func (w *ActivityWatchdog) Stop() {
	w.once.Do(func() {
		close(w.stopCh)
		if w.cancel != nil {
			w.cancel()
		}
	})
}
