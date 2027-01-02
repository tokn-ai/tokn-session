import { type MouseEvent, type ReactNode, useLayoutEffect, useRef } from "react";
import { createPortal } from "react-dom";
import { ActionNotificationHost } from "./ActionNotifications";

function isBackdrop(event: MouseEvent<HTMLDialogElement>): boolean {
  if (event.target !== event.currentTarget) return false;
  const rect = event.currentTarget.getBoundingClientRect();
  return event.clientX < rect.left || event.clientX > rect.right || event.clientY < rect.top || event.clientY > rect.bottom;
}

export function PreviewDialog({ label, class_name, children, on_close }: {
  label: string; class_name: string; children: ReactNode; on_close: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const backdrop_pressed = useRef(false);
  useLayoutEffect(() => {
    const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const element = dialog.current!;
    element.showModal();
    return () => {
      element.close();
      if (opener?.isConnected) opener.focus({ preventScroll: true });
    };
  }, []);
  return createPortal(<dialog ref={dialog} className={class_name} aria-label={label}
    onPointerDown={(event) => { backdrop_pressed.current = event.button === 0 && isBackdrop(event); }}
    onPointerCancel={() => { backdrop_pressed.current = false; }}
    onClick={(event) => {
      const started_outside = backdrop_pressed.current;
      backdrop_pressed.current = false;
      if (started_outside && event.button === 0 && isBackdrop(event)) on_close();
    }}
    onCancel={(event) => { event.preventDefault(); on_close(); }}>
    {children}
    <ActionNotificationHost />
  </dialog>, document.body);
}
