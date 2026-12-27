package testdatagen

import "fmt"

// HighRiskCorpus provides deterministic edge-case strings for property/fuzz/curated topics.
var HighRiskCorpus = []string{
	"",
	"   ",
	"中文与 emoji 🐉 测试",
	"line1\nline2\t\"quoted\"\\'slash\\",
	"../traversal/attempt",
	"__proto__",
	"constructor",
}

// NewReferenceRegistry constructs the default starter registry shipped with eucli-test-base.
// Downstream repositories extend or replace topics/presets here while keeping the engine contract intact.
func NewReferenceRegistry() *Registry {
	reg := NewRegistry(func(ctx *AtomContext) error {
		return ctx.WriteJSON("base/config.json", map[string]any{
			"schemaVersion": 1,
			"sandboxToken":  ctx.DeterministicToken("base"),
			"createdAt":     ctx.Clock.Format("2006-01-02T15:04:05Z"),
		})
	})

	reg.RegisterTopic(TopicAtom{
		Name:        "minimal",
		Description: "最小可启动业务记录样例",
		Run: func(ctx *AtomContext) error {
			return ctx.WriteJSON(fmt.Sprintf("batches/%s/minimal.json", ctx.BatchPrefix), map[string]any{
				"id":        ctx.BatchPrefix + "-item-001",
				"title":     "minimal-record",
				"timestamp": ctx.Clock.Format("2006-01-02T15:04:05Z"),
			})
		},
	})

	reg.RegisterTopic(TopicAtom{
		Name:        "showcase",
		Description: "高质量固化边缘语料样例（含中文、转义、空值与原型污染键）",
		Run: func(ctx *AtomContext) error {
			return ctx.WriteJSON(fmt.Sprintf("batches/%s/showcase.json", ctx.BatchPrefix), map[string]any{
				"batch":  ctx.BatchPrefix,
				"corpus": HighRiskCorpus,
				"custom": ctx.Custom,
			})
		},
	})

	reg.RegisterTopic(TopicAtom{
		Name:        "stress",
		Description: "受控固定种子随机规模样本（按 --scale 生成条目）",
		Run: func(ctx *AtomContext) error {
			items := make([]map[string]any, 0, ctx.Scale)
			for i := 0; i < ctx.Scale; i++ {
				items = append(items, map[string]any{
					"id":     fmt.Sprintf("%s-rand-%03d", ctx.BatchPrefix, i+1),
					"weight": ctx.RNG.IntN(1000),
					"tag":    HighRiskCorpus[ctx.RNG.IntN(len(HighRiskCorpus))],
				})
			}
			return ctx.WriteJSON(fmt.Sprintf("batches/%s/stress.json", ctx.BatchPrefix), map[string]any{
				"batch": ctx.BatchPrefix,
				"count": len(items),
				"items": items,
			})
		},
	})

	reg.RegisterTopic(TopicAtom{
		Name:          "frozen-corrupt-v1",
		Description:   "冻结独立故障样本：截断损坏配置（不可混用与追加）",
		StandaloneRaw: true,
		Run: func(ctx *AtomContext) error {
			return ctx.WriteFile("base/config.json", []byte(`{"schemaVersion": 1, "corrupt": `))
		},
	})

	reg.RegisterPreset(Preset{
		Name:        "minimal",
		Description: "最小可启动基底",
		Topics:      []string{"minimal"},
	})
	reg.RegisterPreset(Preset{
		Name:        "showcase",
		Description: "基底 + 固化高危语料样例",
		Topics:      []string{"minimal", "showcase"},
	})
	reg.RegisterPreset(Preset{
		Name:        "stress",
		Description: "基底 + 受控随机批量样本",
		Topics:      []string{"minimal", "stress"},
	})
	reg.RegisterPreset(Preset{
		Name:        "frozen-corrupt",
		Description: "冻结损坏配置故障演练样本",
		Topics:      []string{"frozen-corrupt-v1"},
	})
	return reg
}
