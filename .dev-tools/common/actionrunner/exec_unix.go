//go:build !windows

package actionrunner

import (
	"context"
	"io"
)

func executeWindowsRawAction(_ context.Context, _, _, _ string, _ []string, _, _ io.Writer) int {
	return 1
}
