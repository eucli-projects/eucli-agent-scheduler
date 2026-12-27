package localinst

import (
	"context"
	"fmt"
	"net"
	"strconv"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

const (
	portDialTimeout  = 150 * time.Millisecond
	portPollInterval = 40 * time.Millisecond
)

// OccupiedPort holds a live TCP listener on 127.0.0.1 for deterministic port-collision tests.
type OccupiedPort struct {
	Port     int
	listener net.Listener
}

// Close releases the held TCP port.
func (o *OccupiedPort) Close() error {
	if o == nil || o.listener == nil {
		return nil
	}
	return o.listener.Close()
}

// ReserveLoopbackPorts simultaneously binds count distinct loopback ports before releasing them,
// avoiding the sequential-bind duplicate-port race.
func ReserveLoopbackPorts(count int) ([]int, error) {
	if count <= 0 {
		return nil, fmt.Errorf("申请端口数量必须为正整数，收到 %d", count)
	}
	listeners := make([]net.Listener, 0, count)
	ports := make([]int, 0, count)
	closeAll := func() {
		for _, ln := range listeners {
			_ = ln.Close()
		}
	}
	for i := 0; i < count; i++ {
		ln, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			closeAll()
			return nil, fmt.Errorf("预占第 %d 个本地空闲端口失败: %w", i+1, err)
		}
		listeners = append(listeners, ln)
		tcpAddr, ok := ln.Addr().(*net.TCPAddr)
		if !ok {
			closeAll()
			return nil, fmt.Errorf("无法解析 TCP 监听地址: %v", ln.Addr())
		}
		ports = append(ports, tcpAddr.Port)
	}
	closeAll()
	return ports, nil
}

// OccupyLoopbackPort binds and holds a loopback TCP listener until Close is called.
func OccupyLoopbackPort() (*OccupiedPort, error) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return nil, fmt.Errorf("占用本地端口失败: %w", err)
	}
	tcpAddr, ok := ln.Addr().(*net.TCPAddr)
	if !ok {
		_ = ln.Close()
		return nil, fmt.Errorf("无法解析监听地址: %v", ln.Addr())
	}
	return &OccupiedPort{Port: tcpAddr.Port, listener: ln}, nil
}

// IsPortListening probes whether 127.0.0.1:port accepts TCP connections.
func IsPortListening(port int) bool {
	addr := net.JoinHostPort("127.0.0.1", strconv.Itoa(port))
	conn, err := net.DialTimeout("tcp", addr, portDialTimeout)
	if err != nil {
		return false
	}
	_ = conn.Close()
	return true
}

// WaitPortClosed polls until 127.0.0.1:port stops listening or timeout expires.
func WaitPortClosed(port int, timeout time.Duration) error {
	start := time.Now()
	deadline := start.Add(timeout)
	for {
		if !IsPortListening(port) {
			return nil
		}
		if time.Now().After(deadline) {
			return &toolutil.TimeoutError{
				Phase:     fmt.Sprintf("wait-port-closed(%d)", port),
				Threshold: timeout,
				Elapsed:   time.Since(start),
			}
		}
		_ = toolutil.WaitContext(context.Background(), portPollInterval)
	}
}
