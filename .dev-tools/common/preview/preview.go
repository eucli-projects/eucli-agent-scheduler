package preview

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"os/signal"
	"regexp"
	"strings"
	"syscall"

	"eucli-test-base-devtools/common/toolutil"
)

var validInstancePattern = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`)

// HostEnvBlocklist lists ambient proxy/override variables that isolated previews should strip.
var HostEnvBlocklist = []string{
	"HTTP_PROXY",
	"HTTPS_PROXY",
	"ALL_PROXY",
	"http_proxy",
	"https_proxy",
	"all_proxy",
}

// ReadyStatus is the single-line JSON readiness contract emitted to stdout by preview launchers.
type ReadyStatus struct {
	Ready    bool              `json:"ready"`
	Instance string            `json:"instance"`
	URL      string            `json:"url,omitempty"`
	Port     int               `json:"port,omitempty"`
	DataDir  string            `json:"dataDir,omitempty"`
	PID      int               `json:"pid,omitempty"`
	Extra    map[string]string `json:"extra,omitempty"`
}

// ValidateInstanceName ensures an instance identifier is path-safe and concise.
func ValidateInstanceName(name string) error {
	if !validInstancePattern.MatchString(name) {
		return fmt.Errorf("非法实例名 %q（仅允许字母/数字/点/下划线/短横线，长度 1..64）", name)
	}
	if strings.Contains(name, "..") {
		return fmt.Errorf("非法实例名 %q（禁止包含 ..）", name)
	}
	return nil
}

// EmitReady writes exactly one compact JSON line (HTML escaping disabled) to stdout,
// and optionally writes the same JSON atomically to readyFilePath.
func EmitReady(stdout io.Writer, readyFilePath string, status ReadyStatus) error {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(status); err != nil {
		return fmt.Errorf("编码就绪状态 JSON 失败: %w", err)
	}
	raw := buf.Bytes()
	if strings.TrimSpace(readyFilePath) != "" {
		if err := toolutil.AtomicWriteFile(readyFilePath, raw, 0o644); err != nil {
			return err
		}
	}
	if stdout != nil {
		if _, err := stdout.Write(raw); err != nil {
			return fmt.Errorf("输出就绪状态到 stdout 失败: %w", err)
		}
	}
	return nil
}

// WaitStopSignal blocks until ctx cancels, OS interrupt/terminate fires, or
// (when watchStdin is true) stdin receives a "stop" line or EOF.
func WaitStopSignal(ctx context.Context, stdin io.Reader, watchStdin bool) string {
	sigCh := make(chan os.Signal, 2)
	signal.Notify(sigCh, os.Interrupt, syscall.SIGTERM)
	defer signal.Stop(sigCh)

	stdinCh := make(chan string, 1)
	if watchStdin && stdin != nil {
		go readStdinStop(stdin, stdinCh)
	}

	select {
	case <-ctx.Done():
		return "context-done"
	case sig := <-sigCh:
		return "signal-" + sig.String()
	case reason := <-stdinCh:
		return reason
	}
}

func readStdinStop(stdin io.Reader, out chan<- string) {
	scanner := bufio.NewScanner(stdin)
	for scanner.Scan() {
		if strings.EqualFold(strings.TrimSpace(scanner.Text()), "stop") {
			out <- "stdin-stop"
			return
		}
	}
	out <- "stdin-eof"
}
