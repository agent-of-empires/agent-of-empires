import { useEffect, useState } from "react";
import { createProject, fetchProjects } from "../../../lib/api";
import type { ProjectInfo } from "../../../lib/types";
import { DirectoryBrowser } from "../../DirectoryBrowser";
import { GhostButton, PANEL, Section } from "../ui";

interface Props {
  profile: string;
  /** Runs the add as the wizard's busy work, so Start session waits for it. */
  track: (work: () => Promise<void>) => Promise<void>;
  onAdded: (path: string) => Promise<void>;
}

export function ProjectStep({ profile, track, onAdded }: Props) {
  const [projects, setProjects] = useState<ProjectInfo[] | null>(null);
  const [adding, setAdding] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [loads, setLoads] = useState(0);

  useEffect(() => {
    let live = true;
    void fetchProjects({ profile: profile || undefined }).then((result) => {
      if (live) setProjects(result ?? []);
    });
    return () => {
      live = false;
    };
  }, [profile, loads]);

  const add = (path: string) =>
    track(async () => {
      setError(null);
      const result = await createProject({ path, scope: "global", profile });
      if (!result.ok) {
        setError(result.error ?? "Couldn't add the Project.");
        return;
      }
      setAdding(false);
      setLoads((n) => n + 1);
      await onAdded(path);
    });

  if (projects === null) return <p className="text-sm text-text-dim">Loading Projects…</p>;

  if (projects.length > 0 && !adding) {
    return (
      <Section title="Your Projects" action={<GhostButton onClick={() => setAdding(true)}>Add another</GhostButton>}>
        <div className={PANEL}>
          {projects.map((p) => (
            <div key={`${p.scope}:${p.name}`} className="px-4 py-2.5 flex items-center gap-4">
              <span className="text-sm text-text-primary">{p.name}</span>
              <span className="font-mono text-xs text-text-dim truncate">{p.path}</span>
            </div>
          ))}
        </div>
      </Section>
    );
  }

  return (
    <div className="flex flex-col gap-4">
      <p className="text-sm text-text-secondary">
        No repo yet? Skip this step and your first session runs in a scratch folder. Clone with git when you're ready,
        then add the folder here or from New session.
      </p>
      <DirectoryBrowser onSelect={(path) => void add(path)} />
      {error && <p className="text-xs text-status-error">{error}</p>}
    </div>
  );
}
