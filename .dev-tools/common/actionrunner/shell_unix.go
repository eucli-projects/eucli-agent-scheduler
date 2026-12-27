//go:build !windows

package actionrunner

func shellExecSpec(command string) (string, []string, string) {
	return "sh", []string{"-c", command}, ""
}
