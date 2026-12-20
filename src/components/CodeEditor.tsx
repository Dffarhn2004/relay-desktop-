import { useEffect, useState } from "react";
import { copyLineDown, copyLineUp, moveLineDown, moveLineUp } from "@codemirror/commands";
import type { Extension } from "@codemirror/state";
import { keymap } from "@codemirror/view";
import CodeMirror from "@uiw/react-codemirror";
import { oneDark } from "@codemirror/theme-one-dark";

const movementKeymap = keymap.of([
  { key: "Alt-ArrowUp", run: moveLineUp },
  { key: "Alt-ArrowDown", run: moveLineDown },
  { key: "Shift-Alt-ArrowUp", run: copyLineUp },
  { key: "Shift-Alt-ArrowDown", run: copyLineDown },
]);

async function languageForFile(path: string): Promise<Extension[]> {
  const ext = path.split(".").pop()?.toLowerCase();
  if (ext === "rs") return [(await import("@codemirror/lang-rust")).rust()];
  if (ext === "html" || ext === "htm") return [(await import("@codemirror/lang-html")).html()];
  if (ext === "css" || ext === "scss") return [(await import("@codemirror/lang-css")).css()];
  if (ext === "json" || ext === "jsonc") return [(await import("@codemirror/lang-json")).json()];
  if (ext === "md" || ext === "mdx") return [(await import("@codemirror/lang-markdown")).markdown()];
  if (["js", "jsx", "ts", "tsx", "mjs", "cjs"].includes(ext ?? "")) {
    const { javascript } = await import("@codemirror/lang-javascript");
    return [javascript({ jsx: ext === "jsx" || ext === "tsx", typescript: ext === "ts" || ext === "tsx" })];
  }
  return [];
}

export default function CodeEditor({
  value,
  path,
  ariaLabel,
  readOnly,
  onChange,
}: {
  value: string;
  path: string;
  ariaLabel: string;
  readOnly: boolean;
  onChange: (value: string) => void;
}) {
  const [extensions, setExtensions] = useState<Extension[]>([]);

  useEffect(() => {
    let cancelled = false;
    setExtensions([]);
    void languageForFile(path).then((next) => {
      if (!cancelled) setExtensions(next);
    }).catch(() => {
      if (!cancelled) setExtensions([]);
    });
    return () => {
      cancelled = true;
    };
  }, [path]);

  return (
    <CodeMirror
      value={value}
      height="100%"
      theme={oneDark}
      extensions={[movementKeymap, ...extensions]}
      onChange={onChange}
      readOnly={readOnly}
      editable={!readOnly}
      basicSetup={{
        lineNumbers: true,
        foldGutter: true,
        highlightActiveLine: true,
        bracketMatching: true,
        autocompletion: true,
        searchKeymap: true,
      }}
      aria-label={ariaLabel}
    />
  );
}
