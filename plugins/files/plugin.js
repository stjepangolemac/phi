function resolvePath(path, cwd) {
  if (typeof path !== "string" || path.length === 0) {
    throw new Error("path must be a non-empty string");
  }
  return path.startsWith("/") ? path : `${cwd}/${path}`;
}

export default function filesPlugin() {
  return {
    name: "files",
    capabilities: [
      {
        name: "files.read",
        signature: "files.read({ path, offset?, limit? })",
        description: "Read a UTF-8 text file. Relative paths use Phi's starting directory.",
        returns: "{ path, content, totalLines, offset, truncated }",
        errors: "Fails when the path is missing, unreadable, or not UTF-8.",
        async run({ path, offset = 1, limit }, { cwd, signal }) {
          signal.throwIfAborted();
          const resolved = resolvePath(path, cwd);
          const content = await Deno.readTextFile(resolved, { signal });
          const lines = content.split("\n");
          const start = Math.max(0, Number(offset) - 1);
          const count = limit == null ? lines.length : Math.max(0, Number(limit));
          return {
            path: resolved,
            content: lines.slice(start, start + count).join("\n"),
            totalLines: lines.length,
            offset: start + 1,
            truncated: start + count < lines.length,
          };
        },
      },
    ],
  };
}
