import type { ReactNode } from "react";

/** Only explicit web destinations can reach the browser or Desktop's opener. */
export function safeWebUrl(url: string): string {
  if (!/^https?:\/\/[^/\\]/i.test(url) || /[\u0000-\u001f\u007f\\]/.test(url)) return "";
  try {
    const parsed = new URL(url);
    return parsed.username || parsed.password ? "" : parsed.href;
  } catch {
    return "";
  }
}

export function WebLink({ url, children, class_name, label }: {
  url: string; children: ReactNode; class_name: string; label?: string;
}) {
  const href = safeWebUrl(url);
  if (!href) return null;
  return <a className={class_name} href={href} title={href} aria-label={label} target="_blank" rel="noopener noreferrer">{children}</a>;
}
