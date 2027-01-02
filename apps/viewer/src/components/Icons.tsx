import type { ReactNode, SVGProps } from "react";

type IconProps = SVGProps<SVGSVGElement>;

function IconBase({ children, ...props }: IconProps & { children: ReactNode }) {
  return (
    <svg
      aria-hidden="true"
      fill="none"
      height="18"
      viewBox="0 0 24 24"
      width="18"
      {...props}
    >
      {children}
    </svg>
  );
}

export function LinkIcon(props: IconProps) {
  return <IconBase {...props}>
    <path d="M9.5 14.5l5-5M10.5 7.5l2.8-2.8a4.25 4.25 0 1 1 6 6l-2.8 2.8m-6 3-1.8 1.8a4.25 4.25 0 1 1-6-6l2.8-2.8"
      stroke="currentColor" strokeWidth="1.65" strokeLinecap="round" strokeLinejoin="round" />
  </IconBase>;
}

export function SearchIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <circle cx="11" cy="11" r="6.5" stroke="currentColor" strokeWidth="1.7" />
      <path d="m16 16 4 4" stroke="currentColor" strokeLinecap="round" strokeWidth="1.7" />
    </IconBase>
  );
}

export function GoalIcon(props: IconProps) {
  return <IconBase {...props} stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.7">
    <path d="M19.8 10.1a8.2 8.2 0 1 1-6-6M16 11a4.2 4.2 0 1 1-3-3M12 12l5-5" />
    <path d="m16 5 3-3v3h3l-3 3h-3z" />
  </IconBase>;
}

export function CompletedGoalIcon(props: IconProps) {
  return <IconBase {...props} stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.7">
    <circle cx="12" cy="12" r="9" /><path d="m8 12 2.6 2.6L16 9" />
  </IconBase>;
}

export function PanelIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <rect height="17" rx="2" stroke="currentColor" strokeWidth="1.7" width="19" x="2.5" y="3.5" />
      <path d="M9 4v16" stroke="currentColor" strokeWidth="1.7" />
    </IconBase>
  );
}

export function InspectorIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <rect height="17" rx="2" stroke="currentColor" strokeWidth="1.7" width="19" x="2.5" y="3.5" />
      <path d="M15 4v16" stroke="currentColor" strokeWidth="1.7" />
    </IconBase>
  );
}

export function TranslateIcon(props: IconProps) {
  return <IconBase {...props} stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.8">
    <path d="M2 5h13M8.5 2.5V5M12.5 5a16 16 0 0 1-9 11M5 8a15 15 0 0 0 7 7" />
    <path d="m13 21 4.5-10L22 21m-7.6-3h6.2" />
  </IconBase>;
}

export function FilterIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <path d="M4 7h16M7 12h10M10 17h4" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" />
    </IconBase>
  );
}

export function ChevronIcon({ className, ...props }: IconProps) {
  return (
    <IconBase className={className} {...props}>
      <path d="m8.5 10 3.5 3.5 3.5-3.5" stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.8" />
    </IconBase>
  );
}

export function CloseIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <path d="m7 7 10 10M17 7 7 17" stroke="currentColor" strokeLinecap="round" strokeWidth="1.8" />
    </IconBase>
  );
}

export function ReasoningIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <path d="M9 18h6M10 21h4M8.2 14.8a7 7 0 1 1 7.6 0c-.8.6-1.3 1.3-1.5 2.2H9.7c-.2-.9-.7-1.6-1.5-2.2Z" stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.6" />
    </IconBase>
  );
}

export function UsageIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <path d="M5 19V12m7 7V5m7 14v-9" stroke="currentColor" strokeLinecap="round" strokeWidth="1.8" />
      <path d="M3.5 20.5h17" stroke="currentColor" strokeLinecap="round" strokeWidth="1.6" />
    </IconBase>
  );
}

export function ToolIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <path d="M14.7 6.2a4.5 4.5 0 0 0-5.8 5.9L3.5 17.5a2.1 2.1 0 0 0 3 3l5.4-5.4a4.5 4.5 0 0 0 5.9-5.8l-2.7 2.6-3-3 2.6-2.7Z" stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.6" />
    </IconBase>
  );
}

export function EditFileIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <path d="m15 5 4 4M4.5 19.5l4.6-1 11-11a2.8 2.8 0 0 0-4-4l-11 11-1 5Z" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" />
    </IconBase>
  );
}

export function ReadFileIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <path d="M13.5 3h-7a1.5 1.5 0 0 0-1.5 1.5v15A1.5 1.5 0 0 0 6.5 21h11a1.5 1.5 0 0 0 1.5-1.5v-11L13.5 3Zm0 .5v5H19M8.5 13h7M8.5 16.5h5" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" />
    </IconBase>
  );
}

export function TechnicalIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <path d="M12 3v4m0 10v4M3 12h4m10 0h4M5.6 5.6l2.8 2.8m7.2 7.2 2.8 2.8m0-12.8-2.8 2.8m-7.2 7.2-2.8 2.8" stroke="currentColor" strokeLinecap="round" strokeWidth="1.6" />
      <circle cx="12" cy="12" r="4" stroke="currentColor" strokeWidth="1.6" />
    </IconBase>
  );
}

export function WarningIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <path d="M10.4 4.6 2.9 18a1.7 1.7 0 0 0 1.5 2.5h15.2a1.7 1.7 0 0 0 1.5-2.5L13.6 4.6a1.8 1.8 0 0 0-3.2 0Z" stroke="currentColor" strokeLinejoin="round" strokeWidth="1.6" />
      <path d="M12 9v4.5m0 3.2v.1" stroke="currentColor" strokeLinecap="round" strokeWidth="1.8" />
    </IconBase>
  );
}

export function BellIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <path d="M18 10.5a6 6 0 0 0-12 0c0 6-2.5 6.8-2.5 7.8h17c0-1-2.5-1.8-2.5-7.8Z" stroke="currentColor" strokeLinejoin="round" strokeWidth="1.6" />
      <path d="M9.5 21h5" stroke="currentColor" strokeLinecap="round" strokeWidth="1.6" />
    </IconBase>
  );
}

export function SettingsIcon(props: IconProps) {
  return <IconBase {...props}>
    <path d="M9.5 3h5l.5 2.2 2 .9 2-1.1 2.5 4.2-1.6 1.6v2.4l1.6 1.6-2.5 4.2-2-1.1-2 .9-.5 2.2h-5L9 18.8l-2-.9-2 1.1-2.5-4.2L4.1 13.2v-2.4L2.5 9.2 5 5l2 1.1 2-.9Z" stroke="currentColor" strokeLinejoin="round" strokeWidth="1.5" />
    <circle cx="12" cy="12" r="3" stroke="currentColor" strokeWidth="1.5" />
  </IconBase>;
}

export function MoreIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <circle cx="5" cy="12" fill="currentColor" r="1.3" />
      <circle cx="12" cy="12" fill="currentColor" r="1.3" />
      <circle cx="19" cy="12" fill="currentColor" r="1.3" />
    </IconBase>
  );
}

export function SendIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <path d="M12 19V5m-6 6 6-6 6 6" stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.8" />
    </IconBase>
  );
}

export function BranchIcon(props: IconProps) {
  return (
    <IconBase {...props}>
      <path d="M7 6v7a4 4 0 0 0 4 4h5m-3-3 3 3-3 3" stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.7" />
      <circle cx="7" cy="4" r="2" stroke="currentColor" strokeWidth="1.7" />
    </IconBase>
  );
}

export function TerminalIcon(props: IconProps) {
  return <IconBase {...props}>
    <rect x="3" y="4.5" width="18" height="15" rx="2" stroke="currentColor" strokeWidth="1.6" />
    <path d="m7 9 3 3-3 3m6 0h4" stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.7" />
  </IconBase>;
}

export function ActivityIcon(props: IconProps) {
  return <IconBase {...props}>
    <path d="M3 12h4l3-7 4 14 3-7h4" stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.7" />
  </IconBase>;
}

export function ServerIcon(props: IconProps) {
  return <IconBase {...props}>
    <rect x="3.5" y="4" width="17" height="6" rx="1.5" stroke="currentColor" strokeWidth="1.6" />
    <rect x="3.5" y="14" width="17" height="6" rx="1.5" stroke="currentColor" strokeWidth="1.6" />
    <path d="M7 7h.1M7 17h.1M11 7h6m-6 10h6" stroke="currentColor" strokeLinecap="round" strokeWidth="1.7" />
  </IconBase>;
}

export function ConnectionIcon(props: IconProps) {
  return <IconBase {...props}>
    <path d="m8 8 3 3m2 2 3 3m-8 0 3-3m2-2 3-3" stroke="currentColor" strokeLinecap="round" strokeWidth="1.6" />
    <circle cx="6" cy="6" r="2.5" stroke="currentColor" strokeWidth="1.6" />
    <circle cx="18" cy="6" r="2.5" stroke="currentColor" strokeWidth="1.6" />
    <circle cx="6" cy="18" r="2.5" stroke="currentColor" strokeWidth="1.6" />
    <circle cx="18" cy="18" r="2.5" stroke="currentColor" strokeWidth="1.6" />
  </IconBase>;
}

export function RefreshIcon(props: IconProps) {
  return <IconBase {...props}>
    <path d="M20 9a8 8 0 0 0-13.5-3L4 8m0-4v4h4m-4 7a8 8 0 0 0 13.5 3l2.5-2m0 4v-4h-4" stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.7" />
  </IconBase>;
}

export function RestartIcon(props: IconProps) {
  return <IconBase {...props}>
    <path d="M4 9a8 8 0 1 1 .5 7M4 4v5h5" stroke="currentColor" strokeLinecap="round" strokeLinejoin="round" strokeWidth="1.7" />
  </IconBase>;
}

export function PromptListIcon(props: IconProps) {
  return <IconBase {...props}>
    <path d="M8 6h12M8 12h12M8 18h8" stroke="currentColor" strokeLinecap="round" strokeWidth="1.6" />
    <path d="M4 6h.1M4 12h.1M4 18h.1" stroke="currentColor" strokeLinecap="round" strokeWidth="2.3" />
  </IconBase>;
}
