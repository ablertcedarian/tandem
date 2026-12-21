import { type JSX, Show } from "solid-js";

/**
 * A title that turns into a text field in place (thread header, sidebar rows): Enter or leaving
 * the field saves, Escape cancels. The caller owns whether it is editing.
 */
export function EditableTitle(props: {
  value: string;
  editing: boolean;
  onEdit: (editing: boolean) => void;
  onSave: (title: string) => void;
  label: string;
  class?: string;
  /** Shown when not editing; the plain value by default. */
  children?: JSX.Element;
}) {
  let cancelled = false;
  const finish = (el: HTMLInputElement) => {
    if (!props.editing) return;
    const next = el.value.trim();
    props.onEdit(false);
    if (!cancelled && next && next !== props.value) props.onSave(next);
  };
  return (
    <Show when={props.editing} fallback={props.children ?? props.value}>
      <input
        class={`editable-title ${props.class ?? ""}`}
        aria-label={props.label}
        value={props.value}
        maxLength={200}
        ref={(el) => {
          cancelled = false;
          queueMicrotask(() => {
            el.focus();
            el.select();
          });
        }}
        onClick={(e) => {
          e.preventDefault();
          e.stopPropagation();
        }}
        onKeyDown={(e) => {
          e.stopPropagation();
          if (e.key === "Enter" && !e.isComposing) {
            e.preventDefault();
            finish(e.currentTarget);
          } else if (e.key === "Escape") {
            e.preventDefault();
            cancelled = true;
            props.onEdit(false);
          }
        }}
        onBlur={(e) => finish(e.currentTarget)}
      />
    </Show>
  );
}
