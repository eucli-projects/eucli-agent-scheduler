package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"time"

	"eucli-test-base-devtools/common/localinst"
	"eucli-test-base-devtools/common/preview"
	"eucli-test-base-devtools/common/toolutil"
)

const (
	probeBuildTimeout = 60 * time.Second
	probeReadyTimeout = 10 * time.Second
	probeHTTPTimeout  = 5 * time.Second
	probeStopGrace    = 2 * time.Second
	probePollStep     = 40 * time.Millisecond
)

func main() {
	os.Exit(run(os.Args[1:], os.Stdout, os.Stderr))
}

func run(args []string, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("verify-isolation", flag.ContinueOnError)
	fs.SetOutput(stderr)
	root := fs.String("root", ".", "目标仓库根目录")
	fs.Usage = func() {
		_, _ = fmt.Fprintf(stdout, "用法: verify-isolation [--root <DIR>]\n\n黑盒验证自隔离底座的 5 项硬不变量（并发隔离、锁冲突、端口冲突、参数优先级、进程树与零污染）。\n")
		fs.SetOutput(stdout)
		fs.PrintDefaults()
	}
	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return 0
		}
		return 2
	}

	absRoot, err := toolutil.CanonicalPath(*root)
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-isolation] %v\n", err)
		return 2
	}
	_, hasGit := os.Stat(filepath.Join(absRoot, ".git"))
	sess, err := localinst.NewSession(localinst.SessionOptions{
		Prefix:   "verify-isolation",
		RepoRoot: absRoot,
		SkipGit:  hasGit != nil,
	})
	if err != nil {
		_, _ = fmt.Fprintf(stderr, "[verify-isolation] 创建隔离会话失败: %v\n", err)
		return 1
	}
	defer func() { _ = sess.Close() }()

	probeBin, err := buildIsolationProbe(sess.TempDir)
	if err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-isolation] 编译隔离探针失败: %v\n", err)
		return 1
	}

	checks := []struct {
		name string
		fn   func(*localinst.Session, string) error
	}{
		{"dual-concurrent-and-lock-conflict", checkDualConcurrentAndLock},
		{"port-collision-rejection", checkPortCollision},
		{"config-precedence-zero-unused-dir", checkConfigPrecedence},
		{"grandchild-process-tree-cleanup", checkGrandchildTreeCleanup},
	}
	for _, c := range checks {
		if err := c.fn(sess, probeBin); err != nil {
			sess.MarkFailed()
			_, _ = fmt.Fprintf(stderr, "[verify-isolation] FAIL (%s): %v\n", c.name, err)
			return 1
		}
		_, _ = fmt.Fprintf(stdout, "[verify-isolation] OK (%s)\n", c.name)
	}

	if err := sess.VerifyZeroPollution(); err != nil {
		sess.MarkFailed()
		_, _ = fmt.Fprintf(stderr, "[verify-isolation] FAIL (zero-pollution): %v\n", err)
		return 1
	}
	_, _ = fmt.Fprintf(stdout, "[verify-isolation] PASS (all 5 isolation invariants verified)\n")
	return 0
}

func checkDualConcurrentAndLock(sess *localinst.Session, probeBin string) error {
	ports, err := localinst.ReserveLoopbackPorts(3)
	if err != nil {
		return err
	}
	alphaDir := filepath.Join(sess.DataDir, "alpha")
	betaDir := filepath.Join(sess.DataDir, "beta")
	alphaReady := filepath.Join(sess.TempDir, "alpha-ready.json")
	betaReady := filepath.Join(sess.TempDir, "beta-ready.json")

	alpha, err := startProbe(sess, probeBin, alphaDir, ports[0], "tok-alpha", alphaReady, nil)
	if err != nil {
		return fmt.Errorf("启动 alpha 失败: %w", err)
	}
	defer func() { _ = alpha.TerminateTree(probeStopGrace) }()

	beta, err := startProbe(sess, probeBin, betaDir, ports[1], "tok-beta", betaReady, nil)
	if err != nil {
		return fmt.Errorf("启动 beta 失败: %w", err)
	}
	defer func() { _ = beta.TerminateTree(probeStopGrace) }()

	if _, err := waitReadyFile(alphaReady); err != nil {
		return fmt.Errorf("alpha 未就绪: %w (out=%s)", err, alpha.Output())
	}
	if _, err := waitReadyFile(betaReady); err != nil {
		return fmt.Errorf("beta 未就绪: %w (out=%s)", err, beta.Output())
	}

	// Cross-token auth MUST return 401; own token MUST return 200 with isolated instance state.
	if status, _, err := probeGet(ports[0], "tok-beta"); err != nil || status != http.StatusUnauthorized {
		return fmt.Errorf("跨实例令牌未被拒绝 (status=%d): %w", status, err)
	}
	if status, body, err := probeGet(ports[0], "tok-alpha"); err != nil || status != http.StatusOK || !strings.Contains(body, "alpha") {
		return fmt.Errorf("alpha 正常请求异常 (status=%d, body=%q): %w", status, body, err)
	}
	if status, body, err := probeGet(ports[1], "tok-beta"); err != nil || status != http.StatusOK || !strings.Contains(body, "beta") {
		return fmt.Errorf("beta 正常请求异常 (status=%d, body=%q): %w", status, body, err)
	}

	// Lock conflict: second process targeting alphaDir MUST exit non-zero without emitting ready file.
	conflictReady := filepath.Join(sess.TempDir, "conflict-ready.json")
	conflict, err := startProbe(sess, probeBin, alphaDir, ports[2], "tok-conflict", conflictReady, nil)
	if err != nil {
		return err
	}
	if waitErr := conflict.Wait(); waitErr == nil {
		return fmt.Errorf("同数据目录并发启动未报错退出")
	}
	if _, statErr := os.Stat(conflictReady); statErr == nil {
		return fmt.Errorf("锁冲突进程竟输出了就绪文件")
	}
	// Alpha must remain healthy after conflict rejection.
	if status, _, err := probeGet(ports[0], "tok-alpha"); err != nil || status != http.StatusOK {
		return fmt.Errorf("锁冲突后 alpha 被误伤 (status=%d): %w", status, err)
	}

	// Terminate both and confirm ports close cleanly.
	_ = alpha.TerminateTree(probeStopGrace)
	_ = beta.TerminateTree(probeStopGrace)
	if err := localinst.WaitPortClosed(ports[0], probeStopGrace); err != nil {
		return err
	}
	return localinst.WaitPortClosed(ports[1], probeStopGrace)
}

func checkPortCollision(sess *localinst.Session, probeBin string) error {
	occ, err := localinst.OccupyLoopbackPort()
	if err != nil {
		return err
	}
	defer func() { _ = occ.Close() }()

	readyFile := filepath.Join(sess.TempDir, "port-collision-ready.json")
	mp, err := startProbe(sess, probeBin, filepath.Join(sess.DataDir, "port-clash"), occ.Port, "tok-clash", readyFile, nil)
	if err != nil {
		return err
	}
	if waitErr := mp.Wait(); waitErr == nil {
		return fmt.Errorf("端口冲突进程未报错退出")
	}
	if _, statErr := os.Stat(readyFile); statErr == nil {
		return fmt.Errorf("端口冲突进程竟输出了就绪文件")
	}
	return nil
}

func checkConfigPrecedence(sess *localinst.Session, probeBin string) error {
	ports, err := localinst.ReserveLoopbackPorts(1)
	if err != nil {
		return err
	}
	cliDir := filepath.Join(sess.DataDir, "prec-cli")
	envDir := filepath.Join(sess.DataDir, "prec-env-never-created")
	readyFile := filepath.Join(sess.TempDir, "prec-ready.json")

	mp, err := startProbe(sess, probeBin, cliDir, ports[0], "tok-prec", readyFile, map[string]string{
		"PROBE_DATA_DIR": envDir,
	})
	if err != nil {
		return err
	}
	defer func() { _ = mp.TerminateTree(probeStopGrace) }()

	st, err := waitReadyFile(readyFile)
	if err != nil {
		return fmt.Errorf("优先级探针未就绪: %w", err)
	}
	if !toolutil.SamePath(st.DataDir, cliDir) {
		return fmt.Errorf("CLI 参数未覆盖 ENV: got=%q want=%q", st.DataDir, cliDir)
	}
	if _, statErr := os.Stat(envDir); !os.IsNotExist(statErr) {
		return fmt.Errorf("被覆盖的 ENV 目录 %q 不应被创建", envDir)
	}
	_ = mp.TerminateTree(probeStopGrace)
	return localinst.WaitPortClosed(ports[0], probeStopGrace)
}

func checkGrandchildTreeCleanup(sess *localinst.Session, probeBin string) error {
	ports, err := localinst.ReserveLoopbackPorts(1)
	if err != nil {
		return err
	}
	gcPortFile := filepath.Join(sess.TempDir, "grandchild.port")
	readyFile := filepath.Join(sess.TempDir, "gc-ready.json")
	mp, err := localinst.StartManagedProcess(context.Background(), localinst.ManagedProcessOptions{
		Command: probeBin,
		Args: []string{
			"--data-dir", filepath.Join(sess.DataDir, "gc-parent"),
			"--port", strconv.Itoa(ports[0]),
			"--token", "tok-gc",
			"--ready-file", readyFile,
			"--spawn-grandchild-port-file", gcPortFile,
		},
		WorkDir: sess.EmptyCWD,
		Env:     sess.IsolatedEnv(nil),
	})
	if err != nil {
		return err
	}
	defer func() { _ = mp.TerminateTree(probeStopGrace) }()

	if _, err := waitReadyFile(readyFile); err != nil {
		return fmt.Errorf("含孙进程探针未就绪: %w", err)
	}
	gcPort, err := waitPortFile(gcPortFile)
	if err != nil {
		return fmt.Errorf("孙进程未监听端口: %w", err)
	}
	if !localinst.IsPortListening(gcPort) {
		return fmt.Errorf("孙进程端口 %d 未处于监听状态", gcPort)
	}
	if err := mp.TerminateTree(probeStopGrace); err != nil {
		return err
	}
	if err := localinst.WaitPortClosed(ports[0], probeStopGrace); err != nil {
		return fmt.Errorf("父进程端口未释放: %w", err)
	}
	if err := localinst.WaitPortClosed(gcPort, probeStopGrace); err != nil {
		return fmt.Errorf("孙进程逃逸未清零（端口 %d 仍在监听）: %w", gcPort, err)
	}
	return nil
}

func waitPortFile(path string) (int, error) {
	deadline := time.Now().Add(probeReadyTimeout)
	for time.Now().Before(deadline) {
		raw, err := os.ReadFile(path)
		if err == nil && len(strings.TrimSpace(string(raw))) > 0 {
			if p, perr := strconv.Atoi(strings.TrimSpace(string(raw))); perr == nil && p > 0 {
				return p, nil
			}
		}
		_ = toolutil.WaitContext(context.Background(), probePollStep)
	}
	return 0, &toolutil.TimeoutError{Phase: "grandchild-port-ready", Threshold: probeReadyTimeout, Elapsed: probeReadyTimeout}
}

func startProbe(sess *localinst.Session, bin, dataDir string, port int, token, readyFile string, extraEnv map[string]string) (*localinst.ManagedProcess, error) {
	ctx := context.Background()
	return localinst.StartManagedProcess(ctx, localinst.ManagedProcessOptions{
		Command: bin,
		Args: []string{
			"--data-dir", dataDir,
			"--port", strconv.Itoa(port),
			"--token", token,
			"--ready-file", readyFile,
		},
		WorkDir: sess.EmptyCWD,
		Env:     sess.IsolatedEnv(extraEnv),
	})
}

func waitReadyFile(path string) (preview.ReadyStatus, error) {
	deadline := time.Now().Add(probeReadyTimeout)
	for time.Now().Before(deadline) {
		raw, err := os.ReadFile(path)
		if err == nil && len(raw) > 0 {
			var st preview.ReadyStatus
			if uerr := json.Unmarshal(raw, &st); uerr == nil && st.Ready {
				return st, nil
			}
		}
		_ = toolutil.WaitContext(context.Background(), probePollStep)
	}
	return preview.ReadyStatus{}, &toolutil.TimeoutError{Phase: "probe-ready", Threshold: probeReadyTimeout, Elapsed: probeReadyTimeout}
}

func probeGet(port int, token string) (int, string, error) {
	client := &http.Client{Timeout: probeHTTPTimeout}
	req, err := http.NewRequestWithContext(context.Background(), http.MethodGet, fmt.Sprintf("http://127.0.0.1:%d/whoami", port), nil)
	if err != nil {
		return 0, "", err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	resp, err := client.Do(req)
	if err != nil {
		return 0, "", err
	}
	defer func() { _ = resp.Body.Close() }()
	body, err := io.ReadAll(resp.Body)
	return resp.StatusCode, string(body), err
}

func buildIsolationProbe(tempDir string) (string, error) {
	srcDir := filepath.Join(tempDir, "probe-src")
	if err := os.MkdirAll(srcDir, 0o755); err != nil {
		return "", err
	}
	if err := os.WriteFile(filepath.Join(srcDir, "go.mod"), []byte("module isolationprobe\n\ngo 1.24\n"), 0o644); err != nil {
		return "", err
	}
	if err := os.WriteFile(filepath.Join(srcDir, "main.go"), []byte(probeSourceCode), 0o644); err != nil {
		return "", err
	}
	binName := "probe"
	if runtime.GOOS == "windows" {
		binName += ".exe"
	}
	outBin := filepath.Join(tempDir, binName)
	ctx, cancel := context.WithTimeout(context.Background(), probeBuildTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, "go", "build", "-o", outBin, ".")
	cmd.Dir = srcDir
	if out, err := cmd.CombinedOutput(); err != nil {
		return "", fmt.Errorf("%w: %s", err, strings.TrimSpace(string(out)))
	}
	return outBin, nil
}

const probeSourceCode = `package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"net"
	"net/http"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
)

func main() {
	dataDir := flag.String("data-dir", "", "")
	port := flag.Int("port", 0, "")
	token := flag.String("token", "", "")
	readyFile := flag.String("ready-file", "", "")
	spawnGCPortFile := flag.String("spawn-grandchild-port-file", "", "")
	actAsGrandchild := flag.String("grandchild-port-file", "", "")
	flag.Parse()

	if *actAsGrandchild != "" {
		ln, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			os.Exit(6)
		}
		defer func() { _ = ln.Close() }()
		p := ln.Addr().(*net.TCPAddr).Port
		_ = os.WriteFile(*actAsGrandchild, []byte(strconv.Itoa(p)), 0o644)
		sigCh := make(chan os.Signal, 1)
		signal.Notify(sigCh, os.Interrupt)
		<-sigCh
		return
	}

	resolvedDir := strings.TrimSpace(*dataDir)
	if resolvedDir == "" {
		resolvedDir = strings.TrimSpace(os.Getenv("PROBE_DATA_DIR"))
	}
	if resolvedDir == "" || *port <= 0 || *token == "" {
		os.Exit(2)
	}
	if err := os.MkdirAll(resolvedDir, 0o755); err != nil {
		os.Exit(3)
	}
	lockPath := filepath.Join(resolvedDir, ".instance.lock")
	lockFile, err := os.OpenFile(lockPath, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o600)
	if err != nil {
		fmt.Fprintf(os.Stderr, "DATA_DIR_IN_USE: %s\n", resolvedDir)
		os.Exit(4)
	}
	defer func() {
		_ = lockFile.Close()
		_ = os.Remove(lockPath)
	}()

	if *spawnGCPortFile != "" {
		child := exec.Command(os.Args[0], "--grandchild-port-file", *spawnGCPortFile)
		if err := child.Start(); err != nil {
			os.Exit(7)
		}
	}

	ln, err := net.Listen("tcp", "127.0.0.1:"+strconv.Itoa(*port))
	if err != nil {
		fmt.Fprintf(os.Stderr, "PORT_IN_USE: %d\n", *port)
		os.Exit(5)
	}
	defer func() { _ = ln.Close() }()

	mux := http.NewServeMux()
	mux.HandleFunc("/whoami", func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer "+*token {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		_, _ = fmt.Fprintf(w, "%s", filepath.Base(resolvedDir))
	})

	payload, _ := json.Marshal(map[string]any{
		"ready":   true,
		"dataDir": resolvedDir,
		"port":    *port,
		"pid":     os.Getpid(),
	})
	if *readyFile != "" {
		_ = os.WriteFile(*readyFile, payload, 0o644)
	}
	_ = http.Serve(ln, mux)
}
`
