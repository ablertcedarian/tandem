import { registerPanel } from "../../shell/extensions";
import { TranscriptPanel } from "./Transcript";

export function register(): void {
  registerPanel({ id: "transcript", slot: "thread-main", title: "Transcript", component: TranscriptPanel });
}
