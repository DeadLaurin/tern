package main

import (
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"text/tabwriter"

	"github.com/tern-agent/tern/internal/config"
)

func printTrustUsage(w io.Writer) {
	fmt.Fprintln(w, `tern trust - approve a workspace to load its .tern extensions

Usage:
  tern trust [path]        trust the workspace (default: current directory)
  tern trust list          list trusted workspaces

Project-local .tern/plugins, .tern/hooks.toml, .tern/mcp.toml and
.tern/config.toml only run after the workspace is explicitly trusted. Trust is
bound to the current contents of .tern: changing those files requires running
"tern trust" again.

Flags:
  -h, --help    show this help`)
}

func printUntrustUsage(w io.Writer) {
	fmt.Fprintln(w, `tern untrust - revoke trust for a workspace

Usage:
  tern untrust [path]      revoke trust for the workspace (default: current directory)
  tern untrust list        list trusted workspaces

Flags:
  -h, --help    show this help`)
}

func trustWorkDir(o runOptions) (string, error) {
	workDir := strings.TrimSpace(o.WorkDir)
	if workDir == "" {
		wd, err := os.Getwd()
		if err != nil {
			return "", err
		}
		workDir = wd
	}
	if abs, err := filepath.Abs(workDir); err == nil {
		workDir = abs
	}
	return workDir, nil
}

func runTrustCommand(args []string, o runOptions) int {
	fs := flag.NewFlagSet("tern trust", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	var help bool
	fs.BoolVar(&help, "help", false, "show help")
	fs.BoolVar(&help, "h", false, "show help")
	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			printTrustUsage(o.Out)
			return 0
		}
		fmt.Fprintf(o.Err, "tern trust: %v\n", err)
		return 2
	}
	if help {
		printTrustUsage(o.Out)
		return 0
	}
	rest := fs.Args()
	if len(rest) > 1 {
		fmt.Fprintf(o.Err, "tern trust: unexpected argument %q\n", rest[1])
		return 2
	}
	if len(rest) == 1 && strings.EqualFold(rest[0], "list") {
		return printTrustedWorkspaces(o)
	}
	workDir := strings.TrimSpace(o.WorkDir)
	if len(rest) == 1 {
		workDir = rest[0]
	}
	o.WorkDir = workDir
	target, err := trustWorkDir(o)
	if err != nil {
		fmt.Fprintf(o.Err, "tern trust: determine working directory: %v\n", err)
		return 1
	}
	if err := config.TrustWorkspace(target); err != nil {
		fmt.Fprintf(o.Err, "tern trust: %v\n", err)
		return 1
	}
	if config.HasProjectExtensions(target) {
		fmt.Fprintf(o.Out, "Trusted workspace %s. Project .tern extensions will load on the next start.\n", target)
	} else {
		fmt.Fprintf(o.Out, "Trusted workspace %s (no project .tern extensions found).\n", target)
	}
	return 0
}

func runUntrustCommand(args []string, o runOptions) int {
	fs := flag.NewFlagSet("tern untrust", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	var help bool
	fs.BoolVar(&help, "help", false, "show help")
	fs.BoolVar(&help, "h", false, "show help")
	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			printUntrustUsage(o.Out)
			return 0
		}
		fmt.Fprintf(o.Err, "tern untrust: %v\n", err)
		return 2
	}
	if help {
		printUntrustUsage(o.Out)
		return 0
	}
	rest := fs.Args()
	if len(rest) > 1 {
		fmt.Fprintf(o.Err, "tern untrust: unexpected argument %q\n", rest[1])
		return 2
	}
	if len(rest) == 1 && strings.EqualFold(rest[0], "list") {
		return printTrustedWorkspaces(o)
	}
	workDir := strings.TrimSpace(o.WorkDir)
	if len(rest) == 1 {
		workDir = rest[0]
	}
	o.WorkDir = workDir
	target, err := trustWorkDir(o)
	if err != nil {
		fmt.Fprintf(o.Err, "tern untrust: determine working directory: %v\n", err)
		return 1
	}
	if err := config.UntrustWorkspace(target); err != nil {
		fmt.Fprintf(o.Err, "tern untrust: %v\n", err)
		return 1
	}
	fmt.Fprintf(o.Out, "Revoked trust for workspace %s.\n", target)
	return 0
}

func printTrustedWorkspaces(o runOptions) int {
	workspaces, err := config.ListTrustedWorkspaces()
	if err != nil {
		fmt.Fprintf(o.Err, "tern trust: %v\n", err)
		return 1
	}
	if len(workspaces) == 0 {
		fmt.Fprintln(o.Out, "No trusted workspaces.")
		return 0
	}
	tw := tabwriter.NewWriter(o.Out, 0, 2, 2, ' ', 0)
	fmt.Fprintln(tw, "PATH\tTRUSTED AT")
	for _, ws := range workspaces {
		fmt.Fprintf(tw, "%s\t%s\n", ws.Path, ws.TrustedAt.Local().Format("2006-01-02 15:04:05"))
	}
	_ = tw.Flush()
	return 0
}
