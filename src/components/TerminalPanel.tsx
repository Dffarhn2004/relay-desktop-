import { useEffect, useRef, useState } from "react";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { FitAddon } from "@xterm/addon-fit";
import { Terminal } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";
import { TerminalSquare } from "lucide-react";
import { friendlyError, invoke } from "../bridge";

interface TerminalOutput {
  sessionId: string;
  data: string;
}

interface TerminalExit {
  sessionId: string;
  exitCode?: number | null;
}

export default function TerminalPanel({
  projectId,
  projectName,
  fontSize = 13,
}: {
  projectId: string;
  projectName: string;
  fontSize?: number;
}) {
  const hostRef = useRef<HTMLDivElement | null>(null);
  const fontSizeRef = useRef(fontSize);
  const activeTerminalRef = useRef<{ terminal: Terminal; refit: () => void } | null>(null);
  const [message, setMessage] = useState("Starting a terminal in this project…");
  const [error, setError] = useState<string | null>(null);
  const [sessionId, setSessionId] = useState<string | null>(null);
  const [requested, setRequested] = useState(false);

  useEffect(() => {
    if (!requested) return;
    const host = hostRef.current;
    if (!host) return;
    let disposed = false;
    let activeSessionId: string | null = null;
    let unlistenOutput: UnlistenFn | undefined;
    let unlistenExit: UnlistenFn | undefined;

    const terminal = new Terminal({
      cursorBlink: true,
      convertEol: true,
      scrollback: 4000,
      fontSize: fontSizeRef.current,
      fontFamily: '"DM Mono", "Cascadia Code", Consolas, monospace',
      theme: {
        background: "#181818",
        foreground: "#d4d4d4",
        cursor: "#d4d4d4",
        selectionBackground: "#264f78",
        black: "#1e1e1e",
        red: "#f48771",
        green: "#89d185",
        yellow: "#d7ba7d",
        blue: "#75beff",
        magenta: "#c586c0",
        cyan: "#9cdcfe",
        white: "#d4d4d4",
        brightBlack: "#858585",
        brightRed: "#f48771",
        brightGreen: "#89d185",
        brightYellow: "#dcdcaa",
        brightBlue: "#75beff",
        brightMagenta: "#c586c0",
        brightCyan: "#9cdcfe",
        brightWhite: "#ffffff",
      },
    });
    const fit = new FitAddon();
    terminal.loadAddon(fit);
    terminal.open(host);
    fit.fit();

    const onResize = () => {
      fit.fit();
      if (activeSessionId) {
        void invoke("resize_terminal", {
          sessionId: activeSessionId,
          cols: terminal.cols,
          rows: terminal.rows,
        }).catch((value) => {
          if (!disposed) setError(friendlyError(value));
        });
      }
    };
    activeTerminalRef.current = { terminal, refit: onResize };

    const start = async () => {
      try {
        unlistenOutput = await listen<TerminalOutput>("terminal://output", (event) => {
          if (activeSessionId && event.payload.sessionId === activeSessionId) {
            terminal.write(event.payload.data);
          }
        });
        unlistenExit = await listen<TerminalExit>("terminal://exit", (event) => {
          if (activeSessionId && event.payload.sessionId === activeSessionId) {
            const suffix =
              typeof event.payload.exitCode === "number"
                ? " (exit code " + event.payload.exitCode + ")"
                : "";
            terminal.writeln("\r\n[terminal process exited" + suffix + "]");
            setMessage("Terminal process exited.");
            setSessionId(null);
            setRequested(false);
            activeSessionId = null;
          }
        });
        const id = await invoke<string>("start_terminal", {
          projectId,
          cols: terminal.cols,
          rows: terminal.rows,
        });
        if (disposed) {
          await invoke("close_terminal", { sessionId: id }).catch(() => undefined);
          return;
        }
        activeSessionId = id;
        setSessionId(id);
        setError(null);
        setMessage("Terminal ready in " + projectName + ".");
        terminal.writeln("Relay terminal — " + projectName);
        terminal.writeln("The shell starts in this project and runs with your account permissions.");
        terminal.writeln("");
        terminal.focus();
        terminal.onData((data) => {
          if (!activeSessionId) return;
          // The backend accepts at most 8 KB per write, so split large pastes.
          const chunks = data.match(/[\s\S]{1,2000}/gu) ?? [];
          void (async () => {
            try {
              for (const chunk of chunks) {
                await invoke("write_terminal", { sessionId: activeSessionId, data: chunk });
              }
            } catch (value) {
              if (!disposed) setError(friendlyError(value));
            }
          })();
        });
        window.addEventListener("resize", onResize);
      } catch (value) {
        if (disposed) return;
        setError(friendlyError(value));
        setMessage("Terminal could not start.");
        terminal.writeln("[Unable to start this terminal session]");
        setRequested(false);
      }
    };

    void start();

    return () => {
      disposed = true;
      activeTerminalRef.current = null;
      window.removeEventListener("resize", onResize);
      unlistenOutput?.();
      unlistenExit?.();
      if (activeSessionId) {
        void invoke("close_terminal", { sessionId: activeSessionId }).catch(() => undefined);
      }
      terminal.dispose();
    };
  }, [projectId, projectName, requested]);

  useEffect(() => {
    fontSizeRef.current = fontSize;
    const active = activeTerminalRef.current;
    if (!active || active.terminal.options.fontSize === fontSize) return;
    active.terminal.options.fontSize = fontSize;
    active.refit();
  }, [fontSize]);

  return (
    <div className="terminal-panel">
      {!requested && !sessionId ? (
        <div className="terminal-empty-state">
          <div>
            <TerminalSquare size={14} />
            <span>{error ?? "Terminal is stopped."}</span>
          </div>
          <button className="secondary-button" onClick={() => { setError(null); setMessage("Starting a terminal in this project…"); setRequested(true); }}>
            <TerminalSquare size={12} />
            Start terminal
          </button>
          <small>The shell starts in this project and runs with your account permissions.</small>
        </div>
      ) : (
        <>
          <div className="terminal-session-row">
            <span className={sessionId ? "terminal-led active" : "terminal-led"} />
            <span>{message}</span>
            {sessionId && <span className="terminal-session-id">session active</span>}
            {error && <span className="terminal-error">{error}</span>}
          </div>
          <div className="terminal-host" ref={hostRef} aria-label="Integrated terminal" />
        </>
      )}
    </div>
  );
}
