package testdatagen

import (
	"encoding/json"
	"fmt"
	"hash/fnv"
	"math/rand/v2"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"eucli-test-base-devtools/common/toolutil"
)

const (
	// ManifestFileName is the ownership marker written into every generated directory.
	ManifestFileName = ".eucli-testdata.json"
	// ToolIdentifier identifies manifests owned by this test-data engine.
	ToolIdentifier = "eucli-testdata"
	// SchemaVersion is checked on --append/--reset/clean to reject mismatched versions.
	SchemaVersion = 1
	// DefaultSeed ensures deterministic output when --seed is omitted.
	DefaultSeed = int64(20261225)
	// DefaultScale is the default item scale factor for randomized/stress topics.
	DefaultScale = 3
)

var baseEpoch = time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)

// Manifest tracks generator ownership and deterministic batch history (zero wall-clock timestamps).
type Manifest struct {
	Tool          string        `json:"tool"`
	SchemaVersion int           `json:"schemaVersion"`
	Batches       []BatchRecord `json:"batches"`
}

// BatchRecord records one generation or append batch deterministically.
type BatchRecord struct {
	BatchIndex  int      `json:"batchIndex"`
	BatchPrefix string   `json:"batchPrefix"`
	Mode        string   `json:"mode"`
	Seed        int64    `json:"seed"`
	Scale       int      `json:"scale"`
	Preset      string   `json:"preset,omitempty"`
	Topics      []string `json:"topics"`
}

// AtomContext passes deterministic clock, seeded RNG, and namespace prefix to each topic atom.
type AtomContext struct {
	OutDir      string
	BatchIndex  int
	BatchPrefix string
	Seed        int64
	Scale       int
	Custom      map[string]any
	Clock       time.Time
	RNG         *rand.Rand
}

// WriteJSON atomically writes a pretty JSON file relative to OutDir.
func (c *AtomContext) WriteJSON(relPath string, v any) error {
	raw, err := json.MarshalIndent(v, "", "  ")
	if err != nil {
		return err
	}
	raw = append(raw, '\n')
	return toolutil.AtomicWriteFile(filepath.Join(c.OutDir, filepath.FromSlash(relPath)), raw, 0o644)
}

// WriteFile atomically writes raw bytes relative to OutDir.
func (c *AtomContext) WriteFile(relPath string, data []byte) error {
	return toolutil.AtomicWriteFile(filepath.Join(c.OutDir, filepath.FromSlash(relPath)), data, 0o644)
}

// DeterministicToken derives a clearly synthetic, low-entropy isolated runtime token.
func (c *AtomContext) DeterministicToken(scope string) string {
	return fmt.Sprintf("local-sandbox-%s-%s-%08x", scope, c.BatchPrefix, c.RNG.Uint32())
}

// TopicAtom represents one decoupled, independently invocable data generation topic.
type TopicAtom struct {
	Name          string
	Description   string
	StandaloneRaw bool
	Run           func(ctx *AtomContext) error
}

// Preset composes a curated list of TopicAtoms.
type Preset struct {
	Name        string
	Description string
	Topics      []string
}

// Registry holds the mandatory base seeder, topic atoms, and presets.
type Registry struct {
	baseSeeder func(ctx *AtomContext) error
	topics     map[string]TopicAtom
	presets    map[string]Preset
}

// NewRegistry creates an empty registry with a mandatory base seeder.
func NewRegistry(baseSeeder func(ctx *AtomContext) error) *Registry {
	return &Registry{
		baseSeeder: baseSeeder,
		topics:     make(map[string]TopicAtom),
		presets:    make(map[string]Preset),
	}
}

// RegisterTopic adds a topic atom, panicking immediately on duplicate or invalid registration.
func (r *Registry) RegisterTopic(t TopicAtom) {
	if strings.TrimSpace(t.Name) == "" || t.Run == nil {
		panic("testdata: invalid TopicAtom registration")
	}
	if _, exists := r.topics[t.Name]; exists {
		panic("testdata: duplicate topic " + t.Name)
	}
	r.topics[t.Name] = t
}

// RegisterPreset adds a preset, panicking immediately on duplicate or unknown topics.
func (r *Registry) RegisterPreset(p Preset) {
	if strings.TrimSpace(p.Name) == "" || len(p.Topics) == 0 {
		panic("testdata: invalid Preset registration")
	}
	if _, exists := r.presets[p.Name]; exists {
		panic("testdata: duplicate preset " + p.Name)
	}
	for _, tn := range p.Topics {
		if _, ok := r.topics[tn]; !ok {
			panic("testdata: preset " + p.Name + " references unknown topic " + tn)
		}
	}
	r.presets[p.Name] = p
}

// Catalog summarizes registered presets and topics for `list`.
type Catalog struct {
	Presets []Preset    `json:"presets"`
	Topics  []TopicInfo `json:"topics"`
}

// TopicInfo is the serializable description of a TopicAtom.
type TopicInfo struct {
	Name          string `json:"name"`
	Description   string `json:"description"`
	StandaloneRaw bool   `json:"standaloneRaw,omitempty"`
}

// Catalog returns sorted presets and topics.
func (r *Registry) Catalog() Catalog {
	presets := make([]Preset, 0, len(r.presets))
	for _, p := range r.presets {
		presets = append(presets, p)
	}
	sort.Slice(presets, func(i, j int) bool { return presets[i].Name < presets[j].Name })

	topics := make([]TopicInfo, 0, len(r.topics))
	for _, t := range r.topics {
		topics = append(topics, TopicInfo{
			Name:          t.Name,
			Description:   t.Description,
			StandaloneRaw: t.StandaloneRaw,
		})
	}
	sort.Slice(topics, func(i, j int) bool { return topics[i].Name < topics[j].Name })
	return Catalog{Presets: presets, Topics: topics}
}

// GenerateOptions configures one generate/append/reset execution.
type GenerateOptions struct {
	OutDir           string
	RepoRoot         string
	ProtectedEnvVars []string
	Preset           string
	Topics           []string
	Seed             int64
	Scale            int
	Append           bool
	Reset            bool
	Custom           map[string]any
}

// GenerateResult reports what batch was written.
type GenerateResult struct {
	OutDir      string   `json:"outDir"`
	Mode        string   `json:"mode"`
	BatchIndex  int      `json:"batchIndex"`
	BatchPrefix string   `json:"batchPrefix"`
	Seed        int64    `json:"seed"`
	Topics      []string `json:"topics"`
}

// CleanOptions configures safe cleanup of a generated directory.
type CleanOptions struct {
	OutDir           string
	RepoRoot         string
	ProtectedEnvVars []string
}

// Generate executes fresh, --append, or --reset generation with full safety guards and rollback.
func (r *Registry) Generate(opts GenerateOptions) (GenerateResult, error) {
	if opts.Append && opts.Reset {
		return GenerateResult{}, fmt.Errorf("--append 与 --reset 互斥，不能同时指定")
	}
	canonOut, err := ValidateSafeTargetDir(opts.OutDir, opts.RepoRoot, opts.ProtectedEnvVars)
	if err != nil {
		return GenerateResult{}, err
	}
	resolvedTopics, isStandalone, err := r.resolveTopics(opts.Preset, opts.Topics, opts.Append)
	if err != nil {
		return GenerateResult{}, err
	}
	seed := opts.Seed
	if seed == 0 {
		seed = DefaultSeed
	}
	scale := opts.Scale
	if scale <= 0 {
		scale = DefaultScale
	}

	manifest, mode, createdNew, err := prepareTargetDir(canonOut, opts.Append, opts.Reset)
	if err != nil {
		return GenerateResult{}, err
	}
	rollback := func() {
		if createdNew {
			_ = toolutil.RemoveAllWithRetry(canonOut)
		}
	}

	batchIdx := len(manifest.Batches) + 1
	prefix := fmt.Sprintf("b%03d", batchIdx)
	batchClock := baseEpoch.Add(time.Duration(batchIdx-1) * 24 * time.Hour)

	if !opts.Append && !isStandalone && r.baseSeeder != nil {
		baseCtx := newAtomContext(canonOut, batchIdx, prefix, seed, scale, batchClock, "base", opts.Custom)
		if err := r.baseSeeder(baseCtx); err != nil {
			rollback()
			return GenerateResult{}, fmt.Errorf("生成必备基底失败: %w", err)
		}
	}

	for _, name := range resolvedTopics {
		atom := r.topics[name]
		atomCtx := newAtomContext(canonOut, batchIdx, prefix, seed, scale, batchClock, name, opts.Custom)
		if err := atom.Run(atomCtx); err != nil {
			rollback()
			return GenerateResult{}, fmt.Errorf("生成主题 %q 失败: %w", name, err)
		}
	}

	manifest.Batches = append(manifest.Batches, BatchRecord{
		BatchIndex:  batchIdx,
		BatchPrefix: prefix,
		Mode:        mode,
		Seed:        seed,
		Scale:       scale,
		Preset:      opts.Preset,
		Topics:      resolvedTopics,
	})
	if err := writeManifest(canonOut, manifest); err != nil {
		rollback()
		return GenerateResult{}, err
	}

	return GenerateResult{
		OutDir:      canonOut,
		Mode:        mode,
		BatchIndex:  batchIdx,
		BatchPrefix: prefix,
		Seed:        seed,
		Topics:      resolvedTopics,
	}, nil
}

// Clean removes a generated directory only after verifying safe path bounds and valid manifest ownership.
func Clean(opts CleanOptions) error {
	canonOut, err := ValidateSafeTargetDir(opts.OutDir, opts.RepoRoot, opts.ProtectedEnvVars)
	if err != nil {
		return err
	}
	info, err := os.Stat(canonOut)
	if err != nil {
		return fmt.Errorf("待清理目录 %q 不存在或不可访问: %w", canonOut, err)
	}
	if !info.IsDir() {
		return fmt.Errorf("待清理路径 %q 不是目录", canonOut)
	}
	if _, err := readAndVerifyManifest(canonOut); err != nil {
		return fmt.Errorf("拒绝清理非本生成器管理的目录 %q: %w", canonOut, err)
	}
	return toolutil.RemoveAllWithRetry(canonOut)
}

func (r *Registry) resolveTopics(presetName string, explicit []string, isAppend bool) ([]string, bool, error) {
	var list []string
	if strings.TrimSpace(presetName) != "" {
		p, ok := r.presets[presetName]
		if !ok {
			return nil, false, fmt.Errorf("未知预设 %q", presetName)
		}
		list = append(list, p.Topics...)
	}
	list = append(list, explicit...)
	if len(list) == 0 {
		if _, ok := r.presets["minimal"]; ok {
			list = append(list, r.presets["minimal"].Topics...)
		} else {
			return nil, false, fmt.Errorf("必须指定 --preset 或 --topic")
		}
	}

	seen := make(map[string]bool, len(list))
	dedup := make([]string, 0, len(list))
	standaloneCount := 0
	for _, name := range list {
		atom, ok := r.topics[name]
		if !ok {
			return nil, false, fmt.Errorf("未知主题 %q", name)
		}
		if seen[name] {
			continue
		}
		seen[name] = true
		if atom.StandaloneRaw {
			standaloneCount++
		}
		dedup = append(dedup, name)
	}
	if standaloneCount > 0 {
		if len(dedup) > 1 {
			return nil, false, fmt.Errorf("冻结/独立故障主题不可与其他常规主题混用: %v", dedup)
		}
		if isAppend {
			return nil, false, fmt.Errorf("冻结/独立故障主题不允许 --append 追加模式")
		}
		return dedup, true, nil
	}
	return dedup, false, nil
}

func prepareTargetDir(canonOut string, isAppend, isReset bool) (Manifest, string, bool, error) {
	empty, err := isDirEmpty(canonOut)
	if err != nil {
		return Manifest{}, "", false, err
	}
	if isAppend {
		m, merr := readAndVerifyManifest(canonOut)
		if merr != nil {
			return Manifest{}, "", false, fmt.Errorf("--append 要求目标目录包含合法标记清单: %w", merr)
		}
		return m, "append", false, nil
	}
	if isReset {
		return prepareResetDir(canonOut, empty)
	}
	if !empty {
		return Manifest{}, "", false, fmt.Errorf("目标目录 %q 非空；请使用空目录、--append 或带标记清单的 --reset", canonOut)
	}
	_, preExistErr := os.Stat(canonOut)
	existedBefore := preExistErr == nil
	if err := os.MkdirAll(canonOut, 0o755); err != nil {
		return Manifest{}, "", false, err
	}
	return newEmptyManifest(), "fresh", !existedBefore, nil
}

func prepareResetDir(canonOut string, empty bool) (Manifest, string, bool, error) {
	if !empty {
		if _, merr := readAndVerifyManifest(canonOut); merr != nil {
			return Manifest{}, "", false, fmt.Errorf("--reset 拒绝清空非本生成器管理的非空目录 %q: %w", canonOut, merr)
		}
		if rerr := toolutil.RemoveAllWithRetry(canonOut); rerr != nil {
			return Manifest{}, "", false, fmt.Errorf("重置目录失败: %w", rerr)
		}
	}
	if err := os.MkdirAll(canonOut, 0o755); err != nil {
		return Manifest{}, "", false, err
	}
	return newEmptyManifest(), "reset", true, nil
}

func newEmptyManifest() Manifest {
	return Manifest{Tool: ToolIdentifier, SchemaVersion: SchemaVersion}
}

func readAndVerifyManifest(dir string) (Manifest, error) {
	raw, err := os.ReadFile(filepath.Join(dir, ManifestFileName))
	if err != nil {
		return Manifest{}, err
	}
	var m Manifest
	if err := json.Unmarshal(raw, &m); err != nil {
		return Manifest{}, fmt.Errorf("标记清单 JSON 损坏: %w", err)
	}
	if m.Tool != ToolIdentifier {
		return Manifest{}, fmt.Errorf("标记清单归属不匹配（tool=%q，期望 %q）", m.Tool, ToolIdentifier)
	}
	if m.SchemaVersion != SchemaVersion {
		return Manifest{}, fmt.Errorf("标记清单版本不匹配（schemaVersion=%d，期望 %d）", m.SchemaVersion, SchemaVersion)
	}
	return m, nil
}

func writeManifest(dir string, m Manifest) error {
	raw, err := json.MarshalIndent(m, "", "  ")
	if err != nil {
		return err
	}
	raw = append(raw, '\n')
	return toolutil.AtomicWriteFile(filepath.Join(dir, ManifestFileName), raw, 0o644)
}

func newAtomContext(outDir string, batchIdx int, prefix string, seed int64, scale int, clock time.Time, scope string, custom map[string]any) *AtomContext {
	h1 := fnv.New64a()
	_, _ = fmt.Fprintf(h1, "%d:%d:%s:lo", seed, batchIdx, scope)
	h2 := fnv.New64a()
	_, _ = fmt.Fprintf(h2, "%d:%d:%s:hi", seed, batchIdx, scope)
	return &AtomContext{
		OutDir:      outDir,
		BatchIndex:  batchIdx,
		BatchPrefix: prefix,
		Seed:        seed,
		Scale:       scale,
		Custom:      custom,
		Clock:       clock,
		RNG:         rand.New(rand.NewPCG(h1.Sum64(), h2.Sum64())),
	}
}
