/** Which machine a new thread goes to: the one last used, while it is connected, else the first connected. */
export const LAST_ENV_KEY = "tandem.lastEnv";

export function pickEnv<E extends { id: string; connected: boolean }>(envs: readonly E[], last: string | null): E | null {
  const live = envs.filter((e) => e.connected);
  return live.find((e) => e.id === last) ?? live[0] ?? null;
}

export function lastEnv(): string | null {
  try {
    return localStorage.getItem(LAST_ENV_KEY);
  } catch {
    return null;
  }
}

export function rememberEnv(id: string): void {
  try {
    localStorage.setItem(LAST_ENV_KEY, id);
  } catch {
    // private mode: nothing to remember
  }
}
