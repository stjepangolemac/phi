export default function searchPlugin() {
  return {
    name: "search",
    capabilities: [
      {
        name: "search.text",
        signature: "search.text({ pattern, paths?, glob?, hidden? })",
        description: "Search file contents with ripgrep from Phi's starting directory.",
        returns: "{ success, exitCode, matches, stderr } with ripgrep JSON matches.",
        errors: "Fails when pattern is absent or ripgrep cannot be started.",
        async run({ pattern, paths = ["."], glob, hidden = false }, { cwd, signal }) {
          if (typeof pattern !== "string") throw new Error("pattern must be a string");
          const args = ["--json", "--line-number"];
          if (hidden) args.push("--hidden");
          if (glob) args.push("--glob", String(glob));
          args.push(pattern, ...paths.map(String));
          const output = await new Deno.Command("rg", {
            cwd,
            args,
            stdout: "piped",
            stderr: "piped",
            signal,
          }).output();
          const text = new TextDecoder().decode(output.stdout);
          const matches = text.trim()
            ? text.trim().split("\n").map((line) => JSON.parse(line))
            : [];
          return {
            success: output.success || output.code === 1,
            exitCode: output.code,
            matches,
            stderr: new TextDecoder().decode(output.stderr),
          };
        },
      },
      {
        name: "search.files",
        signature: "search.files({ pattern?, glob?, hidden? })",
        description: "List files with ripgrep from Phi's starting directory.",
        returns: "{ success, exitCode, files, stderr }.",
        errors: "Fails when ripgrep cannot be started.",
        async run({ pattern, glob, hidden = false }, { cwd, signal }) {
          const args = ["--files"];
          if (hidden) args.push("--hidden");
          if (glob) args.push("--glob", String(glob));
          const output = await new Deno.Command("rg", {
            cwd,
            args,
            stdout: "piped",
            stderr: "piped",
            signal,
          }).output();
          const files = new TextDecoder().decode(output.stdout)
            .split("\n")
            .filter((file) => !pattern || file.includes(String(pattern)));
          return {
            success: output.success,
            exitCode: output.code,
            files,
            stderr: new TextDecoder().decode(output.stderr),
          };
        },
      },
    ],
  };
}
