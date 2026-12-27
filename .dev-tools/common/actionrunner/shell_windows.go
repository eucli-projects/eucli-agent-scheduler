//go:build windows

package actionrunner

// buildShellCommandParts returns the executable and raw Win32 command line using
// `/d /s /c "..."` so commands that begin and end with quotes execute verbatim.
func shellExecSpec(command string) (string, []string, string) {
	return "cmd.exe", nil, `cmd.exe /d /s /c "` + command + `"`
}
