import { FormEvent, useEffect, useState } from "react";
import { apiJson } from "../lib/apiClient";

type PruneStatus = {
  enabled: boolean;
  interval_hours: number;
  min_age_days: number;
  keep_original: boolean;
  running: boolean;
  last_run: string | null;
  last_result: {
    files_pruned: number;
    files_failed: number;
    records_before: number;
    records_after: number;
    bytes_before: number;
    bytes_after: number;
  } | null;
};

const mb = (n: number) => `${(n / 1e6).toFixed(1)} MB`;

export function Settings() {
  const [currentPassword, setCurrentPassword] = useState("");
  const [newPassword, setNewPassword] = useState("");
  const [message, setMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  // null until loaded: the toggle stays disabled rather than guessing.
  const [imagesEnabled, setImagesEnabled] = useState<boolean | null>(null);

  const [prune, setPrune] = useState<PruneStatus | null>(null);
  const [pruneBusy, setPruneBusy] = useState(false);

  useEffect(() => {
    void apiJson<PruneStatus>("/admin/settings/dataset-prune")
      .then(setPrune)
      .catch(() => undefined);
  }, []);

  async function savePrune(event: FormEvent) {
    event.preventDefault();
    if (!prune) return;
    setMessage(null);
    setError(null);
    try {
      const body = await apiJson<PruneStatus>("/admin/settings/dataset-prune", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          enabled: prune.enabled,
          interval_hours: prune.interval_hours,
          min_age_days: prune.min_age_days,
          keep_original: prune.keep_original
        })
      });
      setPrune(body);
      setMessage("Dataset prune settings saved.");
    } catch (error) {
      setError(error instanceof Error ? error.message : "Dataset prune settings update failed.");
    }
  }

  async function runPrune() {
    setMessage(null);
    setError(null);
    setPruneBusy(true);
    try {
      const body = await apiJson<PruneStatus>("/admin/settings/dataset-prune/run", { method: "POST" });
      setPrune(body);
      setMessage("Dataset prune finished.");
    } catch (error) {
      setError(error instanceof Error ? error.message : "Dataset prune failed.");
    } finally {
      setPruneBusy(false);
    }
  }

  useEffect(() => {
    void apiJson<{ images_enabled: boolean }>("/admin/settings/images")
      .then((body) => setImagesEnabled(body.images_enabled))
      .catch(() => undefined);
  }, []);

  async function toggleImages(value: boolean) {
    setMessage(null);
    setError(null);
    try {
      const body = await apiJson<{ images_enabled: boolean }>("/admin/settings/images", {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ images_enabled: value })
      });
      setImagesEnabled(body.images_enabled);
      setMessage(body.images_enabled ? "Image generation enabled." : "Image generation disabled.");
    } catch (error) {
      setError(error instanceof Error ? error.message : "Image setting update failed.");
    }
  }

  async function changePassword(event: FormEvent) {
    event.preventDefault();
    setMessage(null);
    setError(null);
    try {
      await apiJson("/admin/auth/password", {
        method: "PATCH",
        skipAuthRedirect: true,
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ current_password: currentPassword, new_password: newPassword })
      });
      setCurrentPassword("");
      setNewPassword("");
      setMessage("Password changed.");
    } catch (error) {
      setError(error instanceof Error ? error.message : "Password change failed.");
    }
  }

  return (
    <section aria-labelledby="settings-title">
      <h1 id="settings-title">Settings</h1>
      {message ? <p role="status">{message}</p> : null}
      {error ? <p role="alert">{error}</p> : null}

      <form onSubmit={changePassword}>
        <h2>Admin password</h2>
        <label>
          Current password
          <input type="password" value={currentPassword} onChange={(event) => setCurrentPassword(event.target.value)} />
        </label>
        <label>
          New password
          <input type="password" minLength={8} value={newPassword} onChange={(event) => setNewPassword(event.target.value)} />
        </label>
        <p className="optional">At least 8 characters.</p>
        <button type="submit">Change password</button>
      </form>

      <h2>Image generation</h2>
      <label className="checkbox-row">
        <input
          type="checkbox"
          checked={imagesEnabled ?? false}
          disabled={imagesEnabled === null}
          onChange={(event) => void toggleImages(event.target.checked)}
        />
        Enable <code>POST /v1/images/generations</code> (served by image pools with Codex providers)
      </label>

      <form onSubmit={savePrune}>
        <h2>Dataset log pruning</h2>
        <p>
          Agent clients resend the whole conversation every turn, so dataset logs repeat the same prompt many times.
          Pruning keeps only the last request of each conversation and drops the earlier ones it contains. It runs
          separately from logging, only on past days, and only on <code>.jsonl</code> files.
        </p>
        <label className="checkbox-row">
          <input
            type="checkbox"
            checked={prune?.enabled ?? false}
            disabled={prune === null}
            onChange={(event) => prune && setPrune({ ...prune, enabled: event.target.checked })}
          />
          Prune automatically
        </label>
        <label>
          Run every (hours)
          <input
            type="number"
            min={1}
            max={720}
            value={prune?.interval_hours ?? 24}
            disabled={prune === null}
            onChange={(event) => prune && setPrune({ ...prune, interval_hours: Number(event.target.value) })}
          />
        </label>
        <label>
          Only prune logs older than (days)
          <input
            type="number"
            min={1}
            max={365}
            value={prune?.min_age_days ?? 1}
            disabled={prune === null}
            onChange={(event) => prune && setPrune({ ...prune, min_age_days: Number(event.target.value) })}
          />
        </label>
        <label className="checkbox-row">
          <input
            type="checkbox"
            checked={prune?.keep_original ?? false}
            disabled={prune === null}
            onChange={(event) => prune && setPrune({ ...prune, keep_original: event.target.checked })}
          />
          Keep the original file (write <code>.pruned.jsonl</code> beside it instead of replacing it)
        </label>
        <button type="submit" disabled={prune === null}>Save prune settings</button>{" "}
        <button type="button" disabled={prune === null || pruneBusy} onClick={() => void runPrune()}>
          Prune now
        </button>
        {prune?.last_run ? (
          <p>
            Last run {new Date(prune.last_run).toLocaleString()}
            {prune.last_result
              ? `: ${prune.last_result.files_pruned} file(s) pruned, ${prune.last_result.records_before} → ${prune.last_result.records_after} records, ${mb(prune.last_result.bytes_before)} → ${mb(prune.last_result.bytes_after)}${prune.last_result.files_failed ? `, ${prune.last_result.files_failed} failed` : ""}`
              : ""}
          </p>
        ) : (
          <p>Not run yet.</p>
        )}
      </form>
    </section>
  );
}
