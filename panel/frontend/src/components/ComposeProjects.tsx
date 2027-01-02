import { useCallback, useEffect, useState, type FormEvent, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { Link } from "react-router-dom";
import { api } from "../api";
import { useServer } from "../context/ServerContext";
import ConfirmDialog from "./ConfirmDialog";
import GithubOidcTrust from "./GithubOidcTrust";

interface ComposeProject {
  id: string;
  server_id: string;
  name: string;
  directory: string;
  env_var: string;
  service: string;
  tag_prefix: string;
  health_timeout_secs: number;
  current_version: string | null;
  status: string;
  last_deployed_at: string | null;
}

interface DeployStep {
  step: string;
  label: string;
  status: string;
  output?: string | null;
}

interface ProjectDeploy {
  id: string;
  version: string;
  previous_version: string | null;
  status: string;
  rolled_back: boolean;
  error: string | null;
  steps: DeployStep[] | null;
  triggered_by: string;
  created_at: string;
  finished_at: string | null;
}

interface Message {
  text: string;
  type: "success" | "error";
}

const INPUT_CLASS =
  "w-full px-3 py-2 border border-dark-500 rounded-lg text-sm font-mono focus:ring-2 focus:ring-accent-500 outline-none";
const LABEL_CLASS = "block text-sm font-medium text-dark-100 mb-1";
const HELP_CLASS = "text-xs text-dark-300 mt-1";
const CARD_CLASS = "bg-dark-800 rounded-lg border border-dark-500 overflow-hidden";
const CARD_TITLE_CLASS = "text-xs font-medium text-dark-300 uppercase font-mono tracking-widest";
const TH_CLASS = "text-left text-xs font-medium text-dark-200 uppercase tracking-widest font-mono px-5 py-3";

const VERSION = /^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$/;

const errorText = (e: unknown, fallback: string) => (e instanceof Error ? e.message : fallback);

const BADGES: Record<string, { label: string; className: string }> = {
  idle: { label: "ready", className: "bg-dark-700 text-dark-200" },
  deploying: { label: "deploying", className: "bg-warn-500/15 text-warn-400 animate-pulse" },
  running: { label: "deploying", className: "bg-warn-500/15 text-warn-400 animate-pulse" },
  succeeded: { label: "succeeded", className: "bg-rust-500/15 text-rust-400" },
  failed: { label: "failed", className: "bg-danger-500/15 text-danger-400" },
};

function Badge({ status }: { status: string }) {
  const badge = BADGES[status] ?? { label: status, className: "bg-dark-700 text-dark-200" };
  return (
    <span className={`inline-flex px-2.5 py-0.5 rounded-full text-xs font-medium shrink-0 ${badge.className}`}>{badge.label}</span>
  );
}

function MessageBar({ message, onClose }: { message: Message | null; onClose: () => void }) {
  if (!message) return null;
  return (
    <div
      role="alert"
      className={`px-4 py-3 rounded-lg text-sm border flex items-start justify-between gap-3 ${
        message.type === "success"
          ? "bg-rust-500/10 text-rust-400 border-rust-500/20"
          : "bg-danger-500/10 text-danger-400 border-danger-500/20"
      }`}
    >
      <span className="min-w-0 break-words">{message.text}</span>
      <button type="button" onClick={onClose} className="font-bold shrink-0" aria-label="Close">&times;</button>
    </div>
  );
}

function ProjectForm({
  project,
  onSaved,
  onClose,
}: {
  project: ComposeProject | null;
  onSaved: (saved: ComposeProject) => void;
  onClose: () => void;
}) {
  const { servers, activeServer } = useServer();
  const [name, setName] = useState(project?.name ?? "");
  const [directory, setDirectory] = useState(project?.directory ?? "");
  const [envVar, setEnvVar] = useState(project?.env_var ?? "");
  const [service, setService] = useState(project?.service ?? "");
  const [tagPrefix, setTagPrefix] = useState(project?.tag_prefix ?? "v");
  const [healthTimeout, setHealthTimeout] = useState(String(project?.health_timeout_secs ?? 120));
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");

  const close = () => {
    if (!saving) onClose();
  };

  const save = async (e: FormEvent) => {
    e.preventDefault();
    setSaving(true);
    setError("");
    const body = {
      name: name.trim(),
      directory: directory.trim(),
      env_var: envVar.trim(),
      service: service.trim(),
      tag_prefix: tagPrefix.trim(),
      health_timeout_secs: Number(healthTimeout),
    };
    try {
      onSaved(
        project
          ? await api.put<ComposeProject>(`/compose-projects/${project.id}`, body)
          : await api.post<ComposeProject>("/compose-projects", { ...body, server_id: activeServer?.id }),
      );
    } catch (err) {
      setError(errorText(err, "The project could not be saved"));
      setSaving(false);
    }
  };

  const title = project ? "Edit compose project" : "Add compose project";
  return createPortal(
    <div
      className="fixed inset-0 z-50 flex items-center justify-center p-4"
      onKeyDown={(e) => {
        if (e.key === "Escape") close();
      }}
    >
      <div className="absolute inset-0 bg-black/60 dp-modal-overlay" onClick={close} />
      <form
        onSubmit={save}
        role="dialog"
        aria-modal="true"
        aria-label={title}
        className="relative bg-dark-800 rounded-lg border border-dark-500 w-full max-w-2xl max-h-[90vh] overflow-y-auto animate-fade-up dp-modal"
      >
        <div className="px-5 py-4 border-b border-dark-600">
          <h2 className={CARD_TITLE_CLASS}>{title}</h2>
          <p className="text-xs text-dark-200 mt-1">
            For an app that already runs with Docker Compose in a folder on{" "}
            {servers.length > 1 && activeServer ? <strong>{activeServer.name}</strong> : "this server"}. DockPanel checks the folder
            when you save. It changes one line in <code className="font-mono">.env</code>, and only when you deploy.
          </p>
        </div>

        <div className="p-5 space-y-4">
          <div>
            <label htmlFor="cp-name" className={LABEL_CLASS}>Name</label>
            <input id="cp-name" autoFocus required value={name} onChange={(e) => setName(e.target.value)} placeholder="my-app" pattern="[A-Za-z0-9][A-Za-z0-9_\-]{0,63}" title="Letters, digits, dashes and underscores" spellCheck={false} className={INPUT_CLASS} />
            <p className={HELP_CLASS}>What the panel calls it: letters, digits, dashes and underscores. For example my-app.</p>
          </div>
          <div>
            <label htmlFor="cp-directory" className={LABEL_CLASS}>Folder</label>
            <input id="cp-directory" required value={directory} onChange={(e) => setDirectory(e.target.value)} placeholder="/home/ubuntu/projects/my-app" spellCheck={false} className={INPUT_CLASS} />
            <p className={HELP_CLASS}>
              The full path of the folder on the server that holds <code className="font-mono">compose.yml</code> and{" "}
              <code className="font-mono">.env</code>.
            </p>
          </div>
          <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
            <div>
              <label htmlFor="cp-env-var" className={LABEL_CLASS}>Version variable</label>
              <input id="cp-env-var" required value={envVar} onChange={(e) => setEnvVar(e.target.value)} placeholder="IMAGE_TAG" pattern="[A-Za-z_][A-Za-z0-9_]{0,63}" title="Letters, digits and underscores, not starting with a digit" spellCheck={false} className={INPUT_CLASS} />
              <p className={HELP_CLASS}>
                The line in <code className="font-mono">.env</code> that holds the version, such as{" "}
                <code className="font-mono">IMAGE_TAG=1.5.0</code>. The compose file must use it:{" "}
                <code className="font-mono block break-all">{"image: ghcr.io/acme/my-app:${IMAGE_TAG}"}</code>
              </p>
            </div>
            <div>
              <label htmlFor="cp-service" className={LABEL_CLASS}>Service to check</label>
              <input id="cp-service" required value={service} onChange={(e) => setService(e.target.value)} placeholder="app" pattern="[a-zA-Z0-9][a-zA-Z0-9._\-]{0,127}" title="A service name from the compose file" spellCheck={false} className={INPUT_CLASS} />
              <p className={HELP_CLASS}>
                The service in the compose file that must be healthy after a deploy. If it is not, DockPanel goes back to the
                version before.
              </p>
            </div>
            <div>
              <label htmlFor="cp-tag-prefix" className={LABEL_CLASS}>Tag prefix</label>
              <input id="cp-tag-prefix" value={tagPrefix} onChange={(e) => setTagPrefix(e.target.value)} placeholder="none" maxLength={32} spellCheck={false} className={INPUT_CLASS} />
              <p className={HELP_CLASS}>
                For GitHub Actions: the part of a git tag that is not the version. With <code className="font-mono">v</code>, tag{" "}
                <code className="font-mono">v1.5.1</code> deploys <code className="font-mono">1.5.1</code>. Empty if your tags have
                none.
              </p>
            </div>
            <div>
              <label htmlFor="cp-health" className={LABEL_CLASS}>Wait for health (seconds)</label>
              <input id="cp-health" type="number" required min={10} max={900} value={healthTimeout} onChange={(e) => setHealthTimeout(e.target.value)} className={INPUT_CLASS} />
              <p className={HELP_CLASS}>How long the service may take to become healthy, from 10 to 900. For example 120.</p>
            </div>
          </div>
          <p className="text-xs text-dark-200">
            <code className="font-mono">compose.yml</code> and <code className="font-mono">.env</code> stay yours to maintain.
            DockPanel writes nothing else to the folder.
          </p>
          {error && (
            <div role="alert" className="bg-danger-500/10 text-danger-400 text-sm px-4 py-3 rounded-lg border border-danger-500/20 break-words">
              {error}
            </div>
          )}
        </div>

        <div className="px-5 py-4 border-t border-dark-600 flex justify-end gap-3">
          <button type="button" onClick={close} disabled={saving} className="px-4 py-2 text-sm text-dark-300 border border-dark-600 rounded-lg hover:text-dark-100 hover:border-dark-400 disabled:opacity-50 transition-colors">
            Cancel
          </button>
          <button type="submit" disabled={saving} className="flex items-center gap-2 px-6 py-2 bg-rust-500 text-white rounded-lg text-sm font-medium hover:bg-rust-600 disabled:opacity-50 transition-colors">
            {saving && <span className="w-4 h-4 border-2 border-white/30 border-t-white rounded-full animate-spin" />}
            {saving ? "Checking..." : project ? "Save" : "Add project"}
          </button>
        </div>
      </form>
    </div>,
    document.body,
  );
}

function DeployEntry({ deploy }: { deploy: ProjectDeploy }) {
  const [open, setOpen] = useState(deploy.status === "running");
  return (
    <div>
      <button
        type="button"
        onClick={() => setOpen(!open)}
        aria-expanded={open}
        className="w-full px-5 py-3 flex flex-wrap items-center justify-between gap-x-4 gap-y-1 hover:bg-dark-700/30 transition-colors text-left"
      >
        <span className="flex flex-wrap items-center gap-2 min-w-0">
          <Badge status={deploy.status} />
          <span className="text-sm text-dark-50 font-mono break-all">
            {deploy.previous_version && <span className="text-dark-300">{deploy.previous_version} &rarr; </span>}
            {deploy.version}
          </span>
          {deploy.rolled_back && (
            <span className="inline-flex px-2 py-0.5 rounded-full text-xs font-medium bg-warn-500/15 text-warn-400">rolled back</span>
          )}
        </span>
        <span className="flex items-center gap-3 text-xs text-dark-300">
          <span className="bg-dark-700 px-1.5 py-0.5 rounded">{deploy.triggered_by}</span>
          {new Date(deploy.created_at).toLocaleString()}
        </span>
      </button>
      {open && (
        <div className="px-5 pb-4 space-y-3">
          {deploy.error && <p className="text-sm text-danger-400 break-words">{deploy.error}</p>}
          {(deploy.steps ?? []).map((s, i) => (
            <div key={i}>
              <p className="text-sm text-dark-100">
                <span aria-hidden className={s.status === "error" ? "text-danger-400" : s.status === "done" ? "text-rust-400" : "text-dark-300"}>
                  {s.status === "error" ? "✗" : s.status === "done" ? "✓" : "…"}
                </span>{" "}
                {s.label || s.step}
                {s.status === "error" && <span className="sr-only"> (failed)</span>}
              </p>
              {s.output && (
                <pre className="mt-1 bg-dark-900 text-dark-100 rounded-lg p-3 text-xs font-mono max-h-64 overflow-auto whitespace-pre-wrap break-words border border-dark-500">
                  {s.output}
                </pre>
              )}
            </div>
          ))}
          {deploy.status === "running" && (
            <p className="text-sm text-dark-200">Deploying. The steps and their output appear here when it is done.</p>
          )}
        </div>
      )}
    </div>
  );
}

/** Rendered with the project's id as `key`: nothing typed, loading or in flight here belongs to another project. */
function ProjectDetail({
  project,
  onEdit,
  onDelete,
  onChanged,
}: {
  project: ComposeProject;
  onEdit: () => void;
  onDelete: () => void;
  onChanged: () => void;
}) {
  const [deploys, setDeploys] = useState<ProjectDeploy[] | null>(null);
  const [historyError, setHistoryError] = useState("");
  const [version, setVersion] = useState("");
  const [starting, setStarting] = useState(false);
  const [message, setMessage] = useState<Message | null>(null);

  const path = `/compose-projects/${project.id}`;
  const running = deploys?.find((d) => d.status === "running")?.id ?? null;
  const busy = starting || running !== null || project.status === "deploying";

  const loadHistory = useCallback(async () => {
    try {
      setDeploys(await api.get<ProjectDeploy[]>(`${path}/deploys`));
      setHistoryError("");
    } catch (e) {
      setHistoryError(errorText(e, "The history could not be loaded"));
    }
  }, [path]);

  // The status changes without this page when a workflow starts a deploy.
  useEffect(() => {
    void loadHistory();
  }, [loadHistory, project.status, project.last_deployed_at]);

  // Only the running deploy is asked for: the whole history carries every step's output.
  useEffect(() => {
    if (!running) return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout>;
    const poll = async () => {
      try {
        const current = await api.get<ProjectDeploy>(`${path}/deploys/${running}`);
        if (cancelled) return;
        setDeploys((all) => all?.map((d) => (d.id === current.id ? current : d)) ?? null);
        if (current.status !== "running") {
          onChanged();
          return;
        }
      } catch {
        // The panel may be restarting; the next round asks again.
      }
      if (!cancelled) timer = setTimeout(poll, 3000);
    };
    timer = setTimeout(poll, 1000);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [path, running, onChanged]);

  const deploy = async (e: FormEvent) => {
    e.preventDefault();
    setStarting(true);
    setMessage(null);
    try {
      await api.post(`${path}/deploy`, { version: version.trim() });
      setVersion("");
      await loadHistory();
      onChanged();
    } catch (err) {
      setMessage({ text: errorText(err, "The deploy could not be started"), type: "error" });
    } finally {
      setStarting(false);
    }
  };

  const wanted = version.trim();
  const invalid = wanted !== "" && !VERSION.test(wanted);

  return (
    <div className="mt-6 space-y-6 animate-fade-up">
      <div className={CARD_CLASS}>
        <div className="px-5 py-4 border-b border-dark-600 flex flex-wrap items-center justify-between gap-2">
          <h2 className={CARD_TITLE_CLASS}>{project.name}</h2>
          <div className="flex items-center gap-2">
            <button type="button" onClick={onEdit} disabled={busy} className="px-3 py-1 bg-dark-700 text-dark-100 rounded-md text-xs font-medium hover:bg-dark-600 disabled:opacity-50 transition-colors">
              Edit
            </button>
            <button type="button" onClick={onDelete} disabled={busy} className="px-3 py-1 bg-danger-500/10 text-danger-400 rounded-md text-xs font-medium hover:bg-danger-500/20 disabled:opacity-50 transition-colors">
              Delete
            </button>
          </div>
        </div>
        <dl className="p-5 grid grid-cols-1 sm:grid-cols-2 md:grid-cols-3 gap-4">
          {[
            ["Folder", project.directory],
            ["Version variable", project.env_var],
            ["Service to check", project.service],
            ["Current version", project.current_version || "—"],
            ["Tag prefix", project.tag_prefix || "none"],
            ["Wait for health", `${project.health_timeout_secs} s`],
          ].map(([label, value]) => (
            <div key={label}>
              <dt className="text-xs font-medium text-dark-300 mb-0.5">{label}</dt>
              <dd className="text-sm text-dark-50 font-mono break-all">{value}</dd>
            </div>
          ))}
        </dl>
      </div>

      <div className={CARD_CLASS}>
        <div className="px-5 py-4 border-b border-dark-600">
          <h2 className={CARD_TITLE_CLASS}>Deploy a version</h2>
        </div>
        <form onSubmit={deploy} className="p-5 space-y-3">
          <MessageBar message={message} onClose={() => setMessage(null)} />
          <label htmlFor="cp-version" className="block text-sm font-medium text-dark-100">Version</label>
          <div className="flex gap-2 max-w-md">
            <input id="cp-version" value={version} onChange={(e) => setVersion(e.target.value)} placeholder="1.5.1" spellCheck={false} autoComplete="off" aria-invalid={invalid} aria-describedby="cp-version-help" className={`${INPUT_CLASS} min-w-0`} />
            <button type="submit" disabled={busy || !wanted || invalid} className="px-4 py-2 bg-rust-500 text-white rounded-lg text-sm font-medium hover:bg-rust-600 disabled:opacity-50 transition-colors flex items-center gap-2 shrink-0">
              {busy && <span className="w-3 h-3 border-2 border-white/30 border-t-white rounded-full animate-spin" />}
              {busy ? "Deploying..." : "Deploy"}
            </button>
          </div>
          <div id="cp-version-help" className="text-xs text-dark-300 space-y-1 max-w-prose">
            {invalid && (
              <p className="text-danger-400">A version is an image tag: letters, digits, dots, dashes and underscores, such as 1.5.1.</p>
            )}
            <p>
              The image tag to run, as your registry names it. DockPanel writes it to{" "}
              <code className="font-mono">{project.env_var}</code>, pulls the images and restarts what changed. An older version works
              too. Images from a private registry need a login under <Link to="/apps" className="text-rust-400 hover:underline">Docker Apps</Link>, Registries.
            </p>
            <p>
              If <code className="font-mono">{project.service}</code> does not become healthy, the version before is put back. That does
              not undo database migrations.
            </p>
          </div>
        </form>
      </div>

      {/* Keyed, so a save still in flight cannot fill another project's form. */}
      <GithubOidcTrust
        key={project.id}
        target={{ kind: "compose-project", id: project.id, name: project.name, tagPrefix: project.tag_prefix }}
      />

      <div className={CARD_CLASS}>
        <div className="px-5 py-4 border-b border-dark-600">
          <h2 className={CARD_TITLE_CLASS}>Deploy history</h2>
        </div>
        {historyError && <p role="alert" className="px-5 py-4 text-sm text-danger-400">{historyError}</p>}
        {deploys === null ? (
          !historyError && <p className="px-5 py-4 text-sm text-dark-300">Loading...</p>
        ) : deploys.length === 0 ? (
          <p className="px-5 py-4 text-sm text-dark-300">No deploys yet.</p>
        ) : (
          <div className="divide-y divide-dark-600">
            {deploys.map((d) => (
              <DeployEntry key={d.id} deploy={d} />
            ))}
          </div>
        )}
      </div>
    </div>
  );
}

export default function ComposeProjects({ tabs }: { tabs: ReactNode }) {
  const [projects, setProjects] = useState<ComposeProject[] | null>(null);
  const [loadError, setLoadError] = useState("");
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [form, setForm] = useState<{ project: ComposeProject | null } | null>(null);
  const [deleting, setDeleting] = useState<ComposeProject | null>(null);
  const [message, setMessage] = useState<Message | null>(null);

  const load = useCallback(async () => {
    try {
      setProjects(await api.get<ComposeProject[]>("/compose-projects"));
      setLoadError("");
    } catch (e) {
      setLoadError(errorText(e, "The projects could not be loaded"));
    }
  }, []);

  // A workflow can start a deploy at any time, so the list asks again by itself.
  const deploying = projects?.some((p) => p.status === "deploying") ?? false;
  useEffect(() => {
    void load();
    const timer = setInterval(load, deploying ? 3000 : 15000);
    return () => clearInterval(timer);
  }, [load, deploying]);

  const selected = projects?.find((p) => p.id === selectedId) ?? null;

  const handleSaved = (saved: ComposeProject) => {
    setMessage({ text: form?.project ? `"${saved.name}" saved.` : `"${saved.name}" added. Nothing was deployed yet.`, type: "success" });
    setForm(null);
    setSelectedId(saved.id);
    void load();
  };

  const handleDelete = async () => {
    if (!deleting) return;
    const { id, name } = deleting;
    setDeleting(null);
    setMessage(null);
    try {
      await api.delete(`/compose-projects/${id}`);
      setSelectedId((current) => (current === id ? null : current));
      setMessage({ text: `"${name}" was removed from the panel. Its folder and containers were left alone.`, type: "success" });
      void load();
    } catch (e) {
      setMessage({ text: errorText(e, "The project could not be deleted"), type: "error" });
    }
  };

  const addButton = (
    <button
      type="button"
      onClick={() => setForm({ project: null })}
      className="px-4 py-2 bg-rust-500 text-white rounded-lg text-sm font-medium hover:bg-rust-600 transition-colors"
    >
      Add project
    </button>
  );

  return (
    <div className="animate-fade-up">
      <div className="page-header">
        <div>
          <h1 className="page-header-title">Git Deploy</h1>
          <p className="page-header-subtitle">Deploy new versions of Docker Compose projects already on the server</p>
        </div>
        {addButton}
      </div>

      {tabs}

      <div className="p-6 lg:p-8">
        {message && (
          <div className="mb-4">
            <MessageBar message={message} onClose={() => setMessage(null)} />
          </div>
        )}
        {loadError && (
          <div className="mb-4">
            <MessageBar message={{ text: loadError, type: "error" }} onClose={() => setLoadError("")} />
          </div>
        )}

        <div className="bg-dark-800 rounded-lg border border-dark-500 overflow-x-auto">
          {projects === null ? (
            <p className="p-12 text-center text-sm text-dark-300">{loadError ? "No projects to show." : "Loading..."}</p>
          ) : projects.length === 0 ? (
            <div className="p-12 text-center">
              <p className="text-dark-200 font-medium">No compose projects yet</p>
              <p className="text-dark-300 text-sm mt-2 mb-3 max-w-md mx-auto">
                Add an app that already runs with Docker Compose in a folder on the server. You can then move it to a new version
                from here or from GitHub Actions.
              </p>
              {addButton}
            </div>
          ) : (
            <table className="w-full">
              <thead>
                <tr className="border-b border-dark-500 bg-dark-900">
                  <th scope="col" className={TH_CLASS}>Name</th>
                  <th scope="col" className={`${TH_CLASS} hidden md:table-cell`}>Folder</th>
                  <th scope="col" className={TH_CLASS}>Version</th>
                  <th scope="col" className={TH_CLASS}>Status</th>
                  <th scope="col" className={`${TH_CLASS} hidden lg:table-cell`}>Last deploy</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-dark-600">
                {projects.map((p) => {
                  const toggle = () => setSelectedId(selectedId === p.id ? null : p.id);
                  return (
                    <tr key={p.id} onClick={toggle} className={`cursor-pointer transition-colors ${selectedId === p.id ? "bg-dark-700/50" : "hover:bg-dark-700/30"}`}>
                      <td className="px-5 py-4 text-sm font-medium text-dark-50 font-mono">
                        <button
                          type="button"
                          aria-expanded={selectedId === p.id}
                          onClick={(e) => {
                            e.stopPropagation();
                            toggle();
                          }}
                          className="text-left break-all hover:underline"
                        >
                          {p.name}
                        </button>
                      </td>
                      <td className="px-5 py-4 text-sm text-dark-200 font-mono break-all hidden md:table-cell">{p.directory}</td>
                      <td className="px-5 py-4 text-sm text-dark-200 font-mono break-all">{p.current_version || "—"}</td>
                      <td className="px-5 py-4"><Badge status={p.status} /></td>
                      <td className="px-5 py-4 text-sm text-dark-200 hidden lg:table-cell">
                        {p.last_deployed_at ? new Date(p.last_deployed_at).toLocaleString() : "—"}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          )}
        </div>

        {selected && (
          <ProjectDetail
            key={selected.id}
            project={selected}
            onEdit={() => setForm({ project: selected })}
            onDelete={() => setDeleting(selected)}
            onChanged={load}
          />
        )}
      </div>

      {form && <ProjectForm project={form.project} onSaved={handleSaved} onClose={() => setForm(null)} />}
      {deleting && (
        <ConfirmDialog
          label={`Remove "${deleting.name}" from the panel?\n\nIts settings, deploy history and GitHub Actions trust are deleted. The folder ${deleting.directory} and its containers are left alone: the app keeps running.`}
          confirmLabel="Remove"
          onConfirm={handleDelete}
          onCancel={() => setDeleting(null)}
        />
      )}
    </div>
  );
}
