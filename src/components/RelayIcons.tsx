import type { ReactNode } from "react";

export type RelayIconName =
  | "hybrid"
  | "chat"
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
  | "approval";

const glyphs: Record<RelayIconName, ReactNode> = {
  hybrid: <><rect x="3" y="4" width="18" height="16" rx="2" /><path d="M12 4v16M6.5 8h2M15.5 8h2M6.5 12h2M15.5 12h2" /></>,
  chat: <><path d="M20 11.5a7.5 7.5 0 0 1-7.5 7.5H6l-3 2v-6.5A7.5 7.5 0 1 1 20 11.5Z" /><path d="M7 10h7M7 13h5" /></>,
  ide: <><path d="m8 6-5 6 5 6M16 6l5 6-5 6M14 4l-4 16" /><circle cx="18.5" cy="18.5" r="2.5" /></>,
  design: <><rect x="3" y="3" width="18" height="18" rx="2" /><path d="M7 7h5v5H7zM14 7h3M14 10h3M7 15h10" /><path d="m16.5 13.5 4 4-3 1-1-5Z" /></>,
  files: <><path d="M3 7.5A2.5 2.5 0 0 1 5.5 5H10l2 2h6.5A2.5 2.5 0 0 1 21 9.5v7a2.5 2.5 0 0 1-2.5 2.5h-13A2.5 2.5 0 0 1 3 16.5Z" /><path d="M3.5 10h17" /></>,
  search: <><circle cx="10.5" cy="10.5" r="6.5" /><path d="m15.5 15.5 5 5" /><path d="M8 10.5h5M10.5 8v5" /></>,
  git: <><circle cx="6" cy="5" r="2" /><circle cx="18" cy="7" r="2" /><circle cx="12" cy="19" r="2" /><path d="M6 7v6a6 6 0 0 0 6 6M18 9v2a4 4 0 0 1-4 4h-2" /></>,
  memory: <><path d="M3 5.5c3-1 6-1 9 1v13c-3-2-6-2-9-1zM21 5.5c-3-1-6-1-9 1v13c3-2 6-2 9-1z" /><path d="M6 9h3M6 12h3M15 9h3M15 12h3" /></>,
  agents: <><circle cx="12" cy="6" r="3" /><circle cx="6" cy="18" r="3" /><circle cx="18" cy="18" r="3" /><path d="m10.5 8.5-3 6M13.5 8.5l3 6M9 18h6" /></>,
  queue: <><path d="M7 4h14M7 10h14M7 16h14M3 4h.01M3 10h.01M3 16h.01" /><path d="M3 21h18" /></>,
  "code-review": <><path d="m8 6-5 6 5 6M16 6l5 6-5 6" /><path d="m10 13 2 2 4-5" /></>,
  "ui-review": <><rect x="3" y="3" width="18" height="18" rx="2" /><path d="M3 8h18M8 8v13M12 12h6M12 15h4" /><path d="m15 18 1.5 1.5L20 16" /></>,
  "security-review": <><path d="M12 3 20 6v5c0 5-3.5 8.5-8 10-4.5-1.5-8-5-8-10V6z" /><path d="m8.5 12 2.2 2.2 4.8-5" /></>,
  approval: <><path d="M5 10V7a7 7 0 0 1 14 0v3" /><rect x="3" y="10" width="18" height="11" rx="2" /><path d="m9 15 2 2 4-4" /></>,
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
      strokeWidth="1.65"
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
