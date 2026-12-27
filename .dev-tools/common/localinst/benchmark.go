package localinst

import (
	"encoding/json"
	"fmt"
	"math"
	"os"
	"sort"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

// BenchmarkOptions configures warmup + multi-round percentile benchmark verification.
type BenchmarkOptions struct {
	Name         string
	WarmupRounds int
	SampleRounds int
	MaxMedian    time.Duration
	MaxP95       time.Duration
}

// BenchmarkResult summarizes sampled timings and pass/fail threshold evaluation.
type BenchmarkResult struct {
	Name    string          `json:"name"`
	Samples []time.Duration `json:"samples"`
	Median  time.Duration   `json:"median"`
	P95     time.Duration   `json:"p95"`
	Passed  bool            `json:"passed"`
}

// BaselineSpec stores reference median and p95 timings for regression gating.
type BaselineSpec struct {
	Name   string        `json:"name"`
	Median time.Duration `json:"median"`
	P95    time.Duration `json:"p95"`
}

// BaselineComparison reports median/p95 regression ratios against a reference baseline.
type BaselineComparison struct {
	BaselineMedian     time.Duration `json:"baselineMedian"`
	BaselineP95        time.Duration `json:"baselineP95"`
	MaxRegressionRatio float64       `json:"maxRegressionRatio"`
	MedianRatio        float64       `json:"medianRatio"`
	P95Ratio           float64       `json:"p95Ratio"`
	MedianRegressed    bool          `json:"medianRegressed"`
	P95Regressed       bool          `json:"p95Regressed"`
	Passed             bool          `json:"passed"`
}

// RunBenchmark warms up fn, records SampleRounds timings, computes median/p95,
// and converts continuous timing metrics into a binary threshold verdict.
func RunBenchmark(opts BenchmarkOptions, fn func() error) (BenchmarkResult, error) {
	if opts.SampleRounds <= 0 {
		return BenchmarkResult{}, fmt.Errorf("基准采样轮次 SampleRounds 必须为正整数，收到 %d", opts.SampleRounds)
	}
	if opts.WarmupRounds < 0 {
		return BenchmarkResult{}, fmt.Errorf("预热轮次 WarmupRounds 不能为负，收到 %d", opts.WarmupRounds)
	}
	for i := 0; i < opts.WarmupRounds; i++ {
		if err := fn(); err != nil {
			return BenchmarkResult{}, fmt.Errorf("基准 %q 第 %d 轮预热失败: %w", opts.Name, i+1, err)
		}
	}

	samples := make([]time.Duration, 0, opts.SampleRounds)
	for i := 0; i < opts.SampleRounds; i++ {
		start := time.Now()
		if err := fn(); err != nil {
			return BenchmarkResult{}, fmt.Errorf("基准 %q 第 %d 轮采样失败: %w", opts.Name, i+1, err)
		}
		samples = append(samples, time.Since(start))
	}

	sorted := append([]time.Duration(nil), samples...)
	sort.Slice(sorted, func(i, j int) bool { return sorted[i] < sorted[j] })
	median := sorted[len(sorted)/2]
	p95 := nearestRankPercentile(sorted, 0.95)

	passed := (opts.MaxMedian <= 0 || median <= opts.MaxMedian) && (opts.MaxP95 <= 0 || p95 <= opts.MaxP95)
	return BenchmarkResult{
		Name:    opts.Name,
		Samples: samples,
		Median:  median,
		P95:     p95,
		Passed:  passed,
	}, nil
}

func nearestRankPercentile(sorted []time.Duration, quantile float64) time.Duration {
	idx := int(math.Ceil(float64(len(sorted))*quantile)) - 1
	if idx < 0 {
		idx = 0
	}
	if idx >= len(sorted) {
		idx = len(sorted) - 1
	}
	return sorted[idx]
}

func validateBaselineSpec(spec BaselineSpec) error {
	if spec.Median <= 0 {
		return fmt.Errorf("基线中位数 median 必须大于 0，收到 %s", spec.Median)
	}
	if spec.P95 < 0 {
		return fmt.Errorf("基线 P95 p95 不能为负，收到 %s", spec.P95)
	}
	if spec.P95 > 0 && spec.P95 < spec.Median {
		return fmt.Errorf("基线 P95 (%s) 不能小于基线中位数 (%s)", spec.P95, spec.Median)
	}
	return nil
}

// CompareBaseline compares measured median and p95 timings against a reference BaselineSpec,
// failing when either regression ratio exceeds maxRegressionRatio (e.g. 0.25 for +25%).
func CompareBaseline(result BenchmarkResult, baseline BaselineSpec, maxRegressionRatio float64) (BaselineComparison, error) {
	if math.IsNaN(maxRegressionRatio) || math.IsInf(maxRegressionRatio, 0) || maxRegressionRatio < 0 {
		return BaselineComparison{}, fmt.Errorf("最大允许退化比例 maxRegressionRatio 必须为非负有限数，收到 %v", maxRegressionRatio)
	}
	if err := validateBaselineSpec(baseline); err != nil {
		return BaselineComparison{}, err
	}

	medianRatio := float64(result.Median-baseline.Median) / float64(baseline.Median)
	var p95Ratio float64
	p95Regressed := false
	if baseline.P95 > 0 {
		p95Ratio = float64(result.P95-baseline.P95) / float64(baseline.P95)
		p95Regressed = p95Ratio > maxRegressionRatio
	}
	medianRegressed := medianRatio > maxRegressionRatio

	return BaselineComparison{
		BaselineMedian:     baseline.Median,
		BaselineP95:        baseline.P95,
		MaxRegressionRatio: maxRegressionRatio,
		MedianRatio:        medianRatio,
		P95Ratio:           p95Ratio,
		MedianRegressed:    medianRegressed,
		P95Regressed:       p95Regressed,
		Passed:             !medianRegressed && !p95Regressed,
	}, nil
}

// LoadBaseline reads and validates a BaselineSpec JSON file.
func LoadBaseline(path string) (BaselineSpec, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return BaselineSpec{}, fmt.Errorf("读取性能基线文件 %q 失败: %w", path, err)
	}
	var spec BaselineSpec
	if err := json.Unmarshal(raw, &spec); err != nil {
		return BaselineSpec{}, fmt.Errorf("解析性能基线文件 %q 失败: %w", path, err)
	}
	if err := validateBaselineSpec(spec); err != nil {
		return BaselineSpec{}, fmt.Errorf("性能基线文件 %q 校验失败: %w", path, err)
	}
	return spec, nil
}

// SaveBaseline validates and atomically persists a BaselineSpec JSON file.
func SaveBaseline(path string, spec BaselineSpec) error {
	if err := validateBaselineSpec(spec); err != nil {
		return fmt.Errorf("拒绝写入非法性能基线: %w", err)
	}
	raw, err := json.MarshalIndent(spec, "", "  ")
	if err != nil {
		return fmt.Errorf("序列化性能基线失败: %w", err)
	}
	raw = append(raw, '\n')
	return toolutil.AtomicWriteFile(path, raw, 0o644)
}
