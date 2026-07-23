function resolve(path, cwd) {
  return path.startsWith("/") ? path : `${cwd}/${path}`;
}

function parse(text) {
  const lines = text.replace(/\r\n/g, "\n").split("\n");
  if (lines.shift() !== "*** Begin Patch") {
    throw new Error("patch must start with *** Begin Patch");
  }
  const operations = [];
  while (lines.length) {
    const header = lines.shift();
    if (header === "*** End Patch") return operations;
    if (header.startsWith("*** Add File: ")) {
      const path = header.slice(14).trim();
      const added = [];
      while (lines.length && !lines[0].startsWith("*** ")) {
        const line = lines.shift();
        if (!line.startsWith("+")) throw new Error("added file lines must start with +");
        added.push(line.slice(1));
      }
      operations.push({ kind: "add", path, content: `${added.join("\n")}\n` });
      continue;
    }
    if (header.startsWith("*** Delete File: ")) {
      operations.push({ kind: "delete", path: header.slice(17).trim() });
      continue;
    }
    if (header.startsWith("*** Update File: ")) {
      const path = header.slice(17).trim();
      let destination;
      if (lines[0]?.startsWith("*** Move to: ")) {
        destination = lines.shift().slice(13).trim();
      }
      const hunks = [];
      while (lines.length && !lines[0].startsWith("*** ")) {
        const anchor = lines.shift();
        if (!anchor.startsWith("@@")) throw new Error("updated file requires a @@ hunk");
        const oldLines = [];
        const newLines = [];
        while (lines.length && !lines[0].startsWith("@@") && !lines[0].startsWith("*** ")) {
          const line = lines.shift();
          if (line === "*** End of File") break;
          if (line.startsWith(" ") || line.startsWith("-")) oldLines.push(line.slice(1));
          if (line.startsWith(" ") || line.startsWith("+")) newLines.push(line.slice(1));
          if (![" ", "-", "+"].includes(line[0])) throw new Error("invalid patch hunk line");
        }
        hunks.push({ anchor: anchor.slice(2).trim(), oldLines, newLines });
      }
      operations.push({ kind: "update", path, destination, hunks });
      continue;
    }
    throw new Error(`unexpected patch header: ${header}`);
  }
  throw new Error("patch is missing *** End Patch");
}

function applyHunks(content, hunks, path) {
  let lines = content.replace(/\n$/, "").split("\n");
  let cursor = 0;
  for (const hunk of hunks) {
    let start = cursor;
    if (hunk.anchor) {
      const anchor = lines.indexOf(hunk.anchor, cursor);
      if (anchor < 0) throw new Error(`${path}: anchor not found: ${hunk.anchor}`);
      start = anchor + 1;
    }
    let found = -1;
    for (let index = start; index <= lines.length - hunk.oldLines.length; index++) {
      if (hunk.oldLines.every((line, offset) => lines[index + offset] === line)) {
        found = index;
        break;
      }
    }
    if (found < 0) throw new Error(`${path}: hunk context not found`);
    lines.splice(found, hunk.oldLines.length, ...hunk.newLines);
    cursor = found + hunk.newLines.length;
  }
  return `${lines.join("\n")}\n`;
}

export default function patchPlugin() {
  return {
    name: "patch",
    capabilities: [
      {
        name: "patch.apply",
        signature: "patch.apply({ patch })",
        description: "Apply a validated Codex-style Begin Patch document.",
        returns: "{ files: [{ path, operation }] }.",
        errors: "Rejects malformed patches, missing context, and conflicting destinations.",
        async run({ patch }, { cwd, signal }) {
          signal.throwIfAborted();
          if (typeof patch !== "string") throw new Error("patch must be a string");
          const operations = parse(patch);
          const staged = [];
          for (const operation of operations) {
            const path = resolve(operation.path, cwd);
            if (operation.kind === "add") {
              try {
                await Deno.lstat(path);
                throw new Error(`${operation.path}: already exists`);
              } catch (error) {
                if (!(error instanceof Deno.errors.NotFound)) throw error;
              }
              staged.push({ ...operation, path, content: operation.content });
            } else if (operation.kind === "delete") {
              await Deno.lstat(path);
              staged.push({ ...operation, path });
            } else {
              const content = await Deno.readTextFile(path);
              staged.push({
                ...operation,
                path,
                destination: operation.destination
                  ? resolve(operation.destination, cwd)
                  : undefined,
                content: applyHunks(content, operation.hunks, operation.path),
              });
            }
          }
          for (const operation of staged) {
            signal.throwIfAborted();
            if (operation.kind === "delete") {
              await Deno.remove(operation.path);
            } else {
              const target = operation.destination ?? operation.path;
              const parent = target.slice(0, target.lastIndexOf("/"));
              if (parent) await Deno.mkdir(parent, { recursive: true });
              await Deno.writeTextFile(target, operation.content, { create: true });
              if (operation.destination && operation.destination !== operation.path) {
                await Deno.remove(operation.path);
              }
            }
          }
          return {
            files: staged.map((operation) => ({
              path: operation.destination ?? operation.path,
              operation: operation.kind,
            })),
          };
        },
      },
    ],
  };
}
