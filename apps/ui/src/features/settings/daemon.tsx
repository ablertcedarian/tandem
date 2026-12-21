import { useSearchParams } from "@solidjs/router";
import { createResource, createSignal, For, Match, Show, Switch } from "solid-js";
import type { RepoSettings, SettingInfo, SettingsDoc, SettingsScope } from "../../gen/proto";
import { useEnvironments } from "../../shell/context";
import type { Environment } from "../../state/environment";
import { Button, Select, toast } from "../../ui";
import { choiceLabel, groupSettings, groupTitle, settingLabel, sourceLabel } from "./model";

function SettingControl(props: { info: SettingInfo; doc: SettingsDoc; onSet: (value: unknown) => Promise<void> }) {
  const explicit = () => Object.hasOwn(props.doc.values, props.info.key);
  const value = () => props.doc.effective[props.info.key] ?? props.info.default;
  const [draft, setDraft] = createSignal<string | null>(null);
  const label = settingLabel(props.info.key);
  return (
    <div class="setting" data-setting={props.info.key}>
      <div class="setting-head">
        <Show when={label !== props.info.key} fallback={<code class="setting-key">{props.info.key}</code>}>
          <strong class="setting-name">{label}</strong>
        </Show>
        <Show when={explicit()}>
          <span class="badge">set here</span>
        </Show>
        <Show when={!explicit() && props.doc.sources?.[props.info.key]}>
          {(src) => (
            <span class="badge muted" data-testid="setting-source" title="Where the value in effect comes from">
              {sourceLabel(src())}
            </span>
          )}
        </Show>
      </div>
      <p class="muted small setting-doc">{props.info.doc}</p>
      <Switch>
        <Match when={props.info.kind.type === "bool"}>
          <label class="checkbox">
            <input type="checkbox" aria-label={label} checked={value() === true} onChange={(e) => void props.onSet(e.currentTarget.checked)} />
            {value() === true ? "On" : "Off"}
          </label>
        </Match>
        <Match when={props.info.kind.type === "one_of" && props.info.kind}>
          {(kind) => (
            <Select
              label={label}
              compact
              value={value() == null ? "" : String(value())}
              options={[
                ...(props.info.nullable ? [{ value: "", label: "Default" }] : []),
                ...(kind() as { choices: string[] }).choices.map((c) => ({ value: c, label: choiceLabel(props.info.key, c) })),
              ]}
              onChange={(v) => void props.onSet(v === "" ? null : v)}
            />
          )}
        </Match>
        <Match when={props.info.kind.type === "string"}>
          <form
            class="row"
            onSubmit={(e) => {
              e.preventDefault();
              const v = draft();
              if (v === null) return;
              void props.onSet(v === "" && props.info.nullable ? null : v).then(() => setDraft(null));
            }}
          >
            <input
              class="input"
              aria-label={label}
              placeholder={props.info.nullable ? "Default" : ""}
              value={draft() ?? (value() == null ? "" : String(value()))}
              onInput={(e) => setDraft(e.currentTarget.value)}
            />
            <Button size="sm" type="submit" disabled={draft() === null}>
              Save
            </Button>
          </form>
        </Match>
      </Switch>
    </div>
  );
}

/**
 * The project's repo `tandem.json` (SPEC §11.3): what it sets, what it ignored, and whether the
 * owner trusts this version. Trust is bound to the file's hash, so an edit (a `git pull`) asks
 * again; until then its values are shown but not applied.
 */
function RepoFileCard(props: { repo: RepoSettings; onTrust: (sha256: string | null) => Promise<void> }) {
  const entries = () => Object.entries(props.repo.values);
  return (
    <section class="settings-section repo-settings" data-testid="repo-settings" data-trusted={props.repo.trusted ? "yes" : "no"}>
      <h2>Repository tandem.json</h2>
      <p class="muted small">
        <code>{props.repo.path}</code> ·{" "}
        {props.repo.trusted ? <strong>trusted</strong> : <strong>not trusted: its values are not applied</strong>}
      </p>
      <Show when={entries().length > 0} fallback={<p class="muted small">It sets nothing this daemon applies per project.</p>}>
        <ul class="plain-list small">
          <For each={entries()}>
            {([k, v]) => (
              <li>
                <code>{k}</code> = <code>{JSON.stringify(v)}</code>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <Show when={(props.repo.errors ?? []).length > 0}>
        <p class="small">Ignored:</p>
        <ul class="plain-list small muted" aria-label="Ignored entries">
          <For each={props.repo.errors ?? []}>{(e) => <li>{e}</li>}</For>
        </ul>
      </Show>
      <Show
        when={props.repo.trusted}
        fallback={
          // An unreadable file (symlink, not a regular file, over 64 KiB) has no hash to trust.
          <Show when={props.repo.sha256 !== ""}>
            <Button size="sm" variant="primary" onClick={() => void props.onTrust(props.repo.sha256)}>
              Trust this file
            </Button>
          </Show>
        }
      >
        <Button size="sm" variant="ghost" onClick={() => void props.onTrust(null)}>
          Stop trusting
        </Button>
      </Show>
    </section>
  );
}

/** Settings rendered from the daemon's own schema, so new keys need no UI change. */
export function DaemonSettingsFor(props: { env: Environment; scope: SettingsScope; only?: (key: string) => boolean }) {
  const [schema] = createResource(
    () => props.env.state() === "connected",
    async (ok) => {
      if (!ok) return [];
      const r = await props.env.call({ type: "settings.schema" }, { quiet: true });
      return r.type === "settings_schema" ? r.settings : [];
    },
  );
  const [doc, { mutate }] = createResource(
    () => (props.env.state() === "connected" ? props.scope : null),
    async (scope) => {
      const r = await props.env.call({ type: "settings.get", scope }, { quiet: true });
      return r.type === "settings" ? r.settings : null;
    },
  );
  const set = async (key: string, value: unknown) => {
    try {
      const r = await props.env.call({ type: "settings.set", scope: props.scope, key, value });
      if (r.type === "settings") mutate(r.settings);
      else {
        const again = await props.env.call({ type: "settings.get", scope: props.scope }, { quiet: true });
        if (again.type === "settings") mutate(again.settings);
      }
      toast(`Saved ${settingLabel(key)}`, "success", 1500);
    } catch (e) {
      toast(`${key}: ${(e as Error).message}`, "warning");
    }
  };
  const trust = async (sha256: string | null) => {
    if (props.scope.type !== "project") return;
    try {
      const r = await props.env.call({ type: "settings.trust_repo", project_id: props.scope.project_id, sha256 });
      if (r.type === "settings") mutate(r.settings);
      toast(sha256 ? "Trusted the repository's tandem.json" : "No longer trusting tandem.json", "success", 1500);
    } catch (e) {
      toast(`tandem.json: ${(e as Error).message}`, "warning");
    }
  };
  const visible = () => (schema() ?? []).filter((s) => (props.scope.type === "daemon" || s.project) && (props.only?.(s.key) ?? true));
  return (
    <Show when={props.env.state() === "connected"} fallback={<p class="muted">{props.env.label} is {props.env.state()}.</p>}>
      <Show when={doc() && schema()} fallback={<p class="muted">Loading…</p>}>
        <Show when={!props.only && doc()?.repo}>{(repo) => <RepoFileCard repo={repo()!} onTrust={trust} />}</Show>
        <For each={groupSettings(visible())}>
          {([group, items]) => (
            <section class="settings-section">
              <Show when={!props.only}>
                <h2>{groupTitle(group)}</h2>
              </Show>
              <For each={items}>{(info) => <SettingControl info={info} doc={doc()!} onSet={(v) => set(info.key, v)} />}</For>
            </section>
          )}
        </For>
      </Show>
    </Show>
  );
}

function EnvPicker(props: { value: string; onChange: (id: string) => void }) {
  const envs = useEnvironments();
  return (
    <Show when={envs.list().length > 1}>
      <Select label="Environment" value={props.value} options={envs.list().map((e) => ({ value: e.id, label: `${e.label} (${e.state()})` }))} onChange={props.onChange} />
    </Show>
  );
}

export function DaemonSettings() {
  const envs = useEnvironments();
  const [envId, setEnvId] = createSignal("");
  const env = () => envs.list().find((e) => e.id === envId()) ?? envs.list().find((e) => e.state() === "connected") ?? envs.list()[0];
  return (
    <Show when={env()} keyed fallback={<p class="muted">Connect to a daemon first.</p>}>
      {(e) => (
        <>
          <EnvPicker value={e.id} onChange={setEnvId} />
          <DaemonSettingsFor env={e} scope={{ type: "daemon" }} />
        </>
      )}
    </Show>
  );
}

export function ProjectSettings() {
  const envs = useEnvironments();
  const [envId, setEnvId] = createSignal("");
  const [projectId, setProjectId] = createSignal("");
  const env = () => envs.list().find((e) => e.id === envId()) ?? envs.list().find((e) => e.state() === "connected") ?? envs.list()[0];
  return (
    <Show when={env()} keyed fallback={<p class="muted">Connect to a daemon first.</p>}>
      {(e) => (
        <>
          <EnvPicker value={e.id} onChange={setEnvId} />
          <Show when={e.projects().length > 0} fallback={<p class="muted">No projects on {e.label} yet. Scratch threads use the daemon settings.</p>}>
            <Select
              label="Project"
              value={projectId() || e.projects()[0]!.project_id}
              options={e.projects().map((p) => ({ value: p.project_id, label: p.name }))}
              onChange={setProjectId}
            />
            <Show when={projectId() || e.projects()[0]!.project_id} keyed>
              {(pid) => <DaemonSettingsFor env={e} scope={{ type: "project", project_id: pid }} />}
            </Show>
          </Show>
        </>
      )}
    </Show>
  );
}

/**
 * New-thread defaults (agent, model, thinking level, access) for a daemon, or overrides for one
 * of its projects. `?env=` and `?project=` preselect (the sidebar's project menu links here).
 */
export function DefaultsSettings() {
  const envs = useEnvironments();
  const [search] = useSearchParams<{ env?: string; project?: string }>();
  const [envId, setEnvId] = createSignal(search.env ?? "");
  const [projectId, setProjectId] = createSignal(search.project ?? "");
  const env = () => envs.list().find((e) => e.id === envId()) ?? envs.list().find((e) => e.state() === "connected") ?? envs.list()[0];
  return (
    <Show when={env()} keyed fallback={<p class="muted">Connect to a daemon first.</p>}>
      {(e) => (
        <>
          <p class="muted">What a new thread starts with. You can still change any of it in the thread.</p>
          <div class="row">
            <EnvPicker value={e.id} onChange={(id) => (setEnvId(id), setProjectId(""))} />
            <Select
              label="Applies to"
              value={e.projects().some((p) => p.project_id === projectId()) ? projectId() : ""}
              options={[{ value: "", label: `Every thread on ${e.label}` }, ...e.projects().map((p) => ({ value: p.project_id, label: `Only ${p.name}` }))]}
              onChange={setProjectId}
            />
          </div>
          <Show when={e.projects().some((p) => p.project_id === projectId()) ? projectId() : "daemon"} keyed>
            {(pid) => (
              <DaemonSettingsFor
                env={e}
                scope={pid === "daemon" ? { type: "daemon" } : { type: "project", project_id: pid }}
                only={(k) => k.startsWith("defaults.")}
              />
            )}
          </Show>
        </>
      )}
    </Show>
  );
}
