import { createContext, useContext } from "solid-js";
import { currentToasts, toast } from "../ui";
import { logClientError } from "../state/clientlog";
import { EnvironmentRegistry } from "../state/environments";

export const environments = new EnvironmentRegistry((env, message) => {
  logClientError(env, message);
  // A failed call usually reaches its caller too, which says what failed ("Rename: …"). Wait for
  // that, and show the generic "<env>: …" notice only when nobody else reported this error.
  setTimeout(() => {
    if (currentToasts().some((t) => !t.leaving && t.message.endsWith(message))) return;
    toast(`${env}: ${message}`, "error");
  }, 0);
});

export const EnvironmentsContext = createContext(environments);

/** The client's environments; one registry per window. */
export function useEnvironments(): EnvironmentRegistry {
  return useContext(EnvironmentsContext);
}

export function threadPath(envId: string, threadId: string): string {
  return `/e/${envId}/t/${threadId}`;
}
