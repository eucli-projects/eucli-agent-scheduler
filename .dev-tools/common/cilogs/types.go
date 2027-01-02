package cilogs

import (
	"bytes"
	"context"
	"errors"
	"os/exec"
)

const (
	// DefaultMaxRuns is the rolling retention limit for archived cloud CI & release runs.
	DefaultMaxRuns = 100
	// LocalArchiveDirName is the self-ignored archive folder at a regular repository's main root.
	LocalArchiveDirName = ".ci-logs"
	// DevSpaceSuffix identifies a multi-branch xxx-dev-space container directory.
	DevSpaceSuffix = "-dev-space"
	// DevSpaceRuntimeDir is the local-only runtime partition inside xxx-dev-space/.
	DevSpaceRuntimeDir = "runtime"
	// DevSpaceArchiveSubdir is the shared archive folder under xxx-dev-space/runtime/.
	DevSpaceArchiveSubdir = "ci-logs"
	// IndexFileName stores the newest-first rolling summary index.
	IndexFileName = "index.json"
	// RunsDirName holds per-run directories (each with meta.json + full.log).
	RunsDirName = "runs"
	// MetaFileName stores full structured run/job/step metadata.
	MetaFileName = "meta.json"
	// LogFileName stores the complete raw GitHub Actions log text.
	LogFileName = "full.log"
	// ArchiveSchemaVersion marks index.json / meta.json format version.
	ArchiveSchemaVersion = 1
)

// CommandResult captures stdout, stderr, and exit code of an external CLI call.
type CommandResult struct {
	Stdout   string
	Stderr   string
	ExitCode int
}

// CommandRunner abstracts process execution for deterministic unit tests.
type CommandRunner interface {
	Capture(ctx context.Context, dir, name string, args ...string) (CommandResult, error)
	LookPath(name string) (string, error)
}

type execRunner struct{}

func (execRunner) Capture(ctx context.Context, dir, name string, args ...string) (CommandResult, error) {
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

func (execRunner) LookPath(name string) (string, error) {
	return exec.LookPath(name)
}

type ghRunItem struct {
	DatabaseID   int64      `json:"databaseId"`
	WorkflowName string     `json:"workflowName"`
	DisplayTitle string     `json:"displayTitle"`
	Event        string     `json:"event"`
	HeadBranch   string     `json:"headBranch"`
	HeadSHA      string     `json:"headSha"`
	Status       string     `json:"status"`
	Conclusion   string     `json:"conclusion"`
	CreatedAt    string     `json:"createdAt"`
	UpdatedAt    string     `json:"updatedAt"`
	URL          string     `json:"url"`
	Jobs         []ghJobRaw `json:"jobs,omitempty"`
}

type ghJobRaw struct {
	DatabaseID  int64       `json:"databaseId"`
	Name        string      `json:"name"`
	Status      string      `json:"status"`
	Conclusion  string      `json:"conclusion"`
	StartedAt   string      `json:"startedAt"`
	CompletedAt string      `json:"completedAt"`
	URL         string      `json:"url"`
	Steps       []ghStepRaw `json:"steps,omitempty"`
}

type ghStepRaw struct {
	Number      int    `json:"number"`
	Name        string `json:"name"`
	Conclusion  string `json:"conclusion"`
	StartedAt   string `json:"startedAt"`
	CompletedAt string `json:"completedAt"`
}

// StepRecord captures one job step's outcome and duration.
type StepRecord struct {
	Number      int    `json:"number"`
	Name        string `json:"name"`
	Conclusion  string `json:"conclusion"`
	StartedAt   string `json:"startedAt,omitempty"`
	CompletedAt string `json:"completedAt,omitempty"`
	DurationSec int64  `json:"durationSec"`
}

// JobRecord captures one job's outcome, duration, and steps.
type JobRecord struct {
	DatabaseID  int64        `json:"databaseId"`
	Name        string       `json:"name"`
	Status      string       `json:"status"`
	Conclusion  string       `json:"conclusion"`
	StartedAt   string       `json:"startedAt,omitempty"`
	CompletedAt string       `json:"completedAt,omitempty"`
	DurationSec int64        `json:"durationSec"`
	URL         string       `json:"url,omitempty"`
	Steps       []StepRecord `json:"steps,omitempty"`
}

// RunRecord is persisted as meta.json inside each run directory.
type RunRecord struct {
	SchemaVersion int         `json:"schemaVersion"`
	DatabaseID    int64       `json:"databaseId"`
	DirName       string      `json:"dirName"`
	WorkflowName  string      `json:"workflowName"`
	DisplayTitle  string      `json:"displayTitle,omitempty"`
	Event         string      `json:"event"`
	HeadBranch    string      `json:"headBranch"`
	HeadSHA       string      `json:"headSha"`
	Status        string      `json:"status"`
	Conclusion    string      `json:"conclusion"`
	CreatedAt     string      `json:"createdAt"`
	UpdatedAt     string      `json:"updatedAt,omitempty"`
	DurationSec   int64       `json:"durationSec"`
	URL           string      `json:"url,omitempty"`
	LogStatus     string      `json:"logStatus"`
	LogError      string      `json:"logError,omitempty"`
	LogBytes      int64       `json:"logBytes"`
	ArchivedAt    string      `json:"archivedAt"`
	Jobs          []JobRecord `json:"jobs,omitempty"`
}

// IndexEntry summarizes one archived run inside index.json.
type IndexEntry struct {
	DatabaseID   int64  `json:"databaseId"`
	DirName      string `json:"dirName"`
	WorkflowName string `json:"workflowName"`
	DisplayTitle string `json:"displayTitle,omitempty"`
	Event        string `json:"event"`
	HeadBranch   string `json:"headBranch"`
	HeadSHA      string `json:"headSha"`
	Conclusion   string `json:"conclusion"`
	CreatedAt    string `json:"createdAt"`
	DurationSec  int64  `json:"durationSec"`
	LogStatus    string `json:"logStatus"`
	LogBytes     int64  `json:"logBytes"`
	URL          string `json:"url,omitempty"`
}

// WorkflowStats aggregates outcome and timing metrics per workflow.
type WorkflowStats struct {
	Total       int   `json:"total"`
	Success     int   `json:"success"`
	Failure     int   `json:"failure"`
	Cancelled   int   `json:"cancelled"`
	Other       int   `json:"other"`
	AvgDuration int64 `json:"avgDurationSec"`
}

// ArchiveStats summarizes the entire retained rolling window.
type ArchiveStats struct {
	TotalRuns      int                      `json:"totalRuns"`
	SuccessCount   int                      `json:"successCount"`
	FailureCount   int                      `json:"failureCount"`
	CancelledCount int                      `json:"cancelledCount"`
	OtherCount     int                      `json:"otherCount"`
	ByWorkflow     map[string]WorkflowStats `json:"byWorkflow"`
}

// ArchiveIndex is stored atomically at <archiveDir>/index.json.
type ArchiveIndex struct {
	SchemaVersion int          `json:"schemaVersion"`
	MaxRuns       int          `json:"maxRuns"`
	ArchiveDir    string       `json:"archiveDir"`
	UpdatedAt     string       `json:"updatedAt"`
	Stats         ArchiveStats `json:"stats"`
	Runs          []IndexEntry `json:"runs"`
}

// SyncOptions configures an incremental cloud log sync.
type SyncOptions struct {
	MaxRuns  int
	Workflow string
	OutDir   string
	Force    bool
}

// SyncResult reports counts and location from Sync or ArchiveRun.
type SyncResult struct {
	ArchiveDir    string       `json:"archiveDir"`
	MaxRuns       int          `json:"maxRuns"`
	FetchedCount  int          `json:"fetchedCount"`
	SkippedCount  int          `json:"skippedCount"`
	PrunedCount   int          `json:"prunedCount"`
	TotalRetained int          `json:"totalRetained"`
	Stats         ArchiveStats `json:"stats"`
}
