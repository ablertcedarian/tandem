import type { SettingInfo, SettingSource } from "../../gen/proto";
import { MODE_LABEL } from "../selection/model";

/** Plain names for the settings people change most; others show their key. */
export const SETTING_LABEL: Record<string, string> = {
  "defaults.harness": "Agent",
  "defaults.account": "Account",
  "defaults.model": "Model",
  "defaults.effort": "Thinking level",
  "defaults.mode": "Access",
  "accounts.auto_switch": "Switch accounts when one runs out",
  "accounts.own_login_last": "Use the default login last",
  "threads.recap": "Summary at the bottom of each thread",
};

const CHOICE_LABEL: Record<string, Record<string, string>> = {
  "defaults.harness": { claude: "Claude Code", codex: "Codex", gemini: "Gemini", acp: "Other ACP agent" },
  "defaults.effort": { minimal: "Minimal", low: "Low", medium: "Medium", high: "High", xhigh: "Extra high", max: "Max" },
  "defaults.mode": MODE_LABEL,
  "members.cap": MODE_LABEL,
};

export function settingLabel(key: string): string {
  return SETTING_LABEL[key] ?? key;
}

export function choiceLabel(key: string, choice: string): string {
  return CHOICE_LABEL[key]?.[choice] ?? choice;
}

const GROUP_TITLE: Record<string, string> = { defaults: "New thread defaults" };

export function groupTitle(group: string): string {
  return GROUP_TITLE[group] ?? group;
}

/** Groups dotted keys by their first segment (`defaults.harness` → "defaults"). */
export function groupSettings(settings: readonly SettingInfo[]): [string, SettingInfo[]][] {
  const groups = new Map<string, SettingInfo[]>();
  for (const s of settings) {
    const g = s.key.includes(".") ? s.key.slice(0, s.key.indexOf(".")) : "general";
    groups.set(g, [...(groups.get(g) ?? []), s]);
  }
  return [...groups.entries()];
}

/** Badge text for where an effective value comes from (SPEC §11.3 layers). */
export function sourceLabel(source: SettingSource): string {
  switch (source) {
    case "project":
      return "project override";
    case "repo":
      return "from tandem.json";
    case "daemon":
      return "daemon setting";
    case "default":
      return "default";
  }
}
