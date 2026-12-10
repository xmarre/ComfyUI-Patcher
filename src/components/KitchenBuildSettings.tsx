import { useState } from "react";
import { api } from "../api";
import type { KitchenBuildCacheStatus, KitchenBuildSettings } from "../types";

function mib(bytes: number) {
  return `${(bytes / 1024 ** 2).toLocaleString(undefined, { maximumFractionDigits: 1 })} MiB`;
}

export function KitchenBuildSettingsPanel({ installationId }: { installationId: string }) {
  const [settings, setSettings] = useState<KitchenBuildSettings | null>(null);
  const [status, setStatus] = useState<KitchenBuildCacheStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);

  async function act(action: () => Promise<void>) {
    setBusy(true);
    setMessage(null);
    try {
      await action();
    } catch (error) {
      setMessage(String(error));
    } finally {
      setBusy(false);
    }
  }

  function change<K extends keyof KitchenBuildSettings>(key: K, value: KitchenBuildSettings[K]) {
    setSettings((current) => current && { ...current, [key]: value });
  }

  function inspect(action: "status" | "clear-wheels" | "clear-compiler" | "install-compiler") {
    return act(async () => setStatus(await api.manageKitchenBuildCache(installationId, action)));
  }

  return (
    <details className="preview" onToggle={(event) => {
      if (event.currentTarget.open && !settings && !busy) {
        void act(async () => setSettings(await api.getKitchenBuildSettings(installationId)));
      }
    }}>
      <summary>Kitchen build settings</summary>
      {settings ? (
        <form className="compact-grid" onSubmit={(event) => {
          event.preventDefault();
          void act(async () => {
            await api.saveKitchenBuildSettings(installationId, settings);
            setMessage("Saved for the next Kitchen operation.");
          });
        }}>
          <div className="grid two compact-grid">
            <label>
              <span className="label">CUDA targets</span>
              <select value={settings.architectureMode}
                onChange={(event) => change("architectureMode", event.target.value as KitchenBuildSettings["architectureMode"])}>
                <option value="auto">Visible GPUs</option>
                <option value="upstream">Upstream defaults</option>
                <option value="custom">Custom</option>
              </select>
            </label>
            {settings.architectureMode === "custom" ? (
              <label>
                <span className="label">Architecture list</span>
                <input value={settings.customArchitectures} placeholder="89;120f" required maxLength={256}
                  onChange={(event) => change("customArchitectures", event.target.value)} />
              </label>
            ) : null}
            <label>
              <span className="label">Maximum native build jobs</span>
              <input type="number" min={1} max={256} placeholder="Automatic"
                value={settings.maxJobs ?? ""}
                onChange={(event) => change("maxJobs", event.target.value ? Number(event.target.value) : null)} />
            </label>
            <label>
              <span className="label">Compiler cache limit (GiB)</span>
              <input type="number" min={1} max={512} required value={settings.compilerCacheGiB || ""}
                onChange={(event) => change("compilerCacheGiB", Number(event.target.value))} />
            </label>
            <label>
              <span className="label">Completed wheel cache limit (GiB)</span>
              <input type="number" min={1} max={512} required value={settings.wheelCacheGiB || ""}
                onChange={(event) => change("wheelCacheGiB", Number(event.target.value))} />
            </label>
            <label>
              <input type="checkbox" checked={settings.compilerCache}
                onChange={(event) => change("compilerCache", event.target.checked)} /> Compiler cache
            </label>
            <label>
              <input type="checkbox" checked={settings.wheelCache}
                onChange={(event) => change("wheelCache", event.target.checked)} /> Completed wheel cache
            </label>
            <label>
              <input type="checkbox" checked={settings.incremental}
                onChange={(event) => change("incremental", event.target.checked)} /> Reuse compatible native build state
            </label>
            <label>
              <input type="checkbox" checked={settings.cleanRebuild}
                onChange={(event) => change("cleanRebuild", event.target.checked)} /> Force clean builds
            </label>
          </div>
          <div className="muted small">
            Local CUDA targets can limit portability. Use upstream defaults for wheels that need to run across different GPU families.
            Force clean builds bypass installed-wheel, compiler-cache and native-state reuse while enabled.
          </div>
          <div className="row gap">
            <button type="submit" disabled={busy}>Save build settings</button>
            <button type="button" className="secondary" disabled={busy} onClick={() => void inspect("status")}>Refresh cache status</button>
            <button type="button" className="secondary" disabled={busy} onClick={() => void inspect("install-compiler")}>Install verified ccache</button>
            <button type="button" className="secondary" disabled={busy} onClick={() => void inspect("clear-compiler")}>Clear compiler cache</button>
            <button type="button" className="secondary" disabled={busy} onClick={() => void inspect("clear-wheels")}>Clear completed wheels</button>
          </div>
        </form>
      ) : null}
      {status ? (
        <div className="muted small">
          <div className="mono">{status.location}</div>
          <div>ccache {status.compilerVersion ?? "unavailable"} · Compiler cache {mib(status.compilerBytes)} · Completed wheels {mib(status.wheelBytes)}</div>
          {status.lastBuild?.map((line, index) => <div key={index}>{line}</div>)}
        </div>
      ) : null}
      {message ? <div className="muted small" role="status">{message}</div> : null}
    </details>
  );
}
