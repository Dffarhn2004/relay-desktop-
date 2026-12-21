import type { ReactNode } from "react";

export type RelayIconName =
  | "hybrid"
  | "chat"
  | "ask"
  | "plan"
  | "ide"
  | "design"
  | "files"
  | "search"
  | "git"
  | "memory"
  | "agents"
  | "queue"
  | "code-review"
  | "ui-review"
  | "security-review"
  | "approval"
  | "run"
  | "pause"
  | "complete"
  | "edit"
  | "running"
  | "retry"
  | "locked";

const glyphs: Record<RelayIconName, ReactNode> = {
  hybrid: <><rect x="3" y="4" width="18" height="16" rx="3" /><path d="M12 4v16" /><path d="M7 9h2M15 9h2M7 14h2M15 14h2" /></>,
  chat: <><path d="M20 11.5a7.5 7.5 0 0 1-7.5 7.5H6l-3 2v-6.5A7.5 7.5 0 1 1 20 11.5Z" /><circle cx="8" cy="12" r=".75" fill="currentColor" stroke="none" /><circle cx="12" cy="12" r=".75" fill="currentColor" stroke="none" /><circle cx="16" cy="12" r=".75" fill="currentColor" stroke="none" /></>,
  ask: <><path d="M20 11.5a7.5 7.5 0 0 1-7.5 7.5H6l-3 2v-6.5A7.5 7.5 0 1 1 20 11.5Z" /><path d="M9.8 9.4a2.25 2.25 0 1 1 3.7 1.75c-.9.7-1.5 1.1-1.5 2.35" /><circle cx="12" cy="16.75" r=".7" fill="currentColor" stroke="none" /></>,
  plan: <><path d="M6 6v12" /><circle cx="6" cy="6" r="2" /><circle cx="6" cy="12" r="2" /><circle cx="6" cy="18" r="2" /><path d="M11 6h7M11 12h7M11 18h7" /></>,
  ide: <><rect x="3" y="4" width="18" height="16" rx="3" /><path d="m9 9-3 3 3 3M15 9l3 3-3 3M13 8l-2 8" /></>,
  design: <><rect x="3" y="3" width="18" height="18" rx="3" /><path d="M7 7h5v5H7zM15 8h3M15 11h3M7 16h6" /><path d="m15.5 14.5 4 4-3 1-1-5Z" /></>,
  files: <><path d="M3 8a3 3 0 0 1 3-3h4l2 2h6a3 3 0 0 1 3 3v6a3 3 0 0 1-3 3H6a3 3 0 0 1-3-3z" /><path d="M3.5 10h17" /></>,
  search: <><circle cx="10.5" cy="10.5" r="6.5" /><path d="m15.5 15.5 5 5" /></>,
  git: <><circle cx="6" cy="5" r="2" /><circle cx="18" cy="7" r="2" /><circle cx="12" cy="19" r="2" /><path d="M6 7v6a6 6 0 0 0 6 6M18 9v2a4 4 0 0 1-4 4h-2" /></>,
  memory: <><path d="M3 6c3-1 6 0 9 2v12c-3-2-6-3-9-2zM21 6c-3-1-6 0-9 2v12c3-2 6-3 9-2z" /><path d="M6 11h3M15 11h3" /></>,
  agents: <><circle cx="12" cy="6" r="3" /><circle cx="6" cy="18" r="3" /><circle cx="18" cy="18" r="3" /><path d="m10.5 8.5-3 6M13.5 8.5l3 6M9 18h6" /></>,
  queue: <><rect x="5" y="3.5" width="14" height="9" rx="2" /><rect x="3.5" y="7.5" width="14" height="9" rx="2" /><rect x="5" y="11.5" width="14" height="9" rx="2" /></>,
  "code-review": <><path d="m7.5 7-4 5 4 5M16.5 7l4 5-4 5" /><path d="m9.5 13 2 2 3.5-4" /></>,
  "ui-review": <><rect x="3" y="4" width="18" height="16" rx="3" /><path d="M3 9h18M7 6.5h.01M10 6.5h.01M12 15l2 2 4-4" /></>,
  "security-review": <><path d="M12 3 20 6v5c0 5-3.5 8.5-8 10-4.5-1.5-8-5-8-10V6z" /><path d="m8.5 12 2.2 2.2 4.8-5" /></>,
  approval: <><path d="M5 10V7a7 7 0 0 1 14 0v3" /><rect x="3" y="10" width="18" height="11" rx="2" /><path d="m9 15 2 2 4-4" /></>,
  run: <><path d="M8 5.5v13l10-6.5z" /></>,
  pause: <><rect x="6" y="4" width="4" height="16" rx="1.5" /><rect x="14" y="4" width="4" height="16" rx="1.5" /></>,
  complete: <><circle cx="12" cy="12" r="9" /><path d="m7.5 12 3 3 6-6" /></>,
  edit: <><path d="m14 5 5 5M4 20l4.2-1 10.7-10.7a2.1 2.1 0 0 0-3-3L5.2 16z" /></>,
  running: <><circle cx="12" cy="12" r="9" /><circle cx="12" cy="12" r="2.5" fill="currentColor" stroke="none" /></>,
  retry: <><path d="M20 11a8 8 0 0 0-14-5L4 8" /><path d="M4 4v4h4M4 13a8 8 0 0 0 14 5l2-2M20 20v-4h-4" /></>,
  locked: <><rect x="4" y="10" width="16" height="11" rx="2.5" /><path d="M7 10V7a5 5 0 0 1 10 0v3M12 14v3" /></>,
};

export function RelayIcon({
  name,
  size = 18,
  active = false,
  className = "",
  label,
}: {
  name: RelayIconName;
  size?: number;
  active?: boolean;
  className?: string;
  label?: string;
}) {
  return (
    <svg
      className={"relay-icon" + (active ? " active" : "") + (className ? " " + className : "")}
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.85"
      strokeLinecap="round"
      strokeLinejoin="round"
      role={label ? "img" : undefined}
      aria-label={label}
      aria-hidden={label ? undefined : true}
      focusable="false"
    >
      {glyphs[name]}
    </svg>
  );
}
