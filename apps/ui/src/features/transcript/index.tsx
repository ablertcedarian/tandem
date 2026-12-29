import { Show } from "solid-js";
import { registerPanel, type ThreadContext } from "../../shell/extensions";
import { Button, Icon } from "../../ui";
import { openRewind } from "./RewindDialog";
import { TranscriptPanel } from "./Transcript";

function RewindHeader(props: Partial<ThreadContext>) {
  return (
    <Show when={props.env && props.threadId}>
      <Button size="sm" variant="ghost" class="rewind-open" aria-label="Rewind" title="Rewind: go back to an earlier message of yours and continue from there" onClick={() => openRewind(props.env!.id, props.threadId!)} data-testid="rewind-open">
        <Icon name="undo" size={14} />
      </Button>
    </Show>
  );
}

export function register(): void {
  registerPanel({ id: "transcript", slot: "thread-main", title: "Transcript", component: TranscriptPanel });
  registerPanel({ id: "rewind", slot: "thread-header", title: "Rewind", order: 90, component: RewindHeader });
}
