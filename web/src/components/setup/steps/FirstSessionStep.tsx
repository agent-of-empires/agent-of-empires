import { Section } from "../ui";

interface Props {
  /** Where the session starts, when the TUI welcome or a Project already says. */
  projectPath: string | null;
  /** No repo is set up, so the session starts in a scratch folder. */
  scratch: boolean;
  /** Agent hooks are approved; only the Daemon host can approve them. */
  hooksApproved: boolean;
}

export function FirstSessionStep({ projectPath, scratch, hooksApproved }: Props) {
  return (
    <div className="flex flex-col gap-6">
      <Section title="Your first session">
        <p className="text-sm text-text-secondary">
          {projectPath ? (
            <>
              Starts in <span className="font-mono text-text-primary">{projectPath}</span>
            </>
          ) : scratch ? (
            "No repo is set up, so it starts in a scratch folder aoe removes when you delete the session."
          ) : (
            "You'll pick the folder it starts in next."
          )}
        </p>
      </Section>
      {!hooksApproved && (
        <p role="note" className="text-sm text-text-secondary">
          Claude Code and most other agents need aoe's status hooks in their settings. Approve them on the computer
          running aoe with <code className="font-mono text-text-primary">aoe hooks approve</code> (
          <code className="font-mono">aoe hooks status</code> lists the files), then start the session.
        </p>
      )}
      <p className="text-sm text-text-secondary">
        Start session opens the new-session form. Pick the agent, write the first prompt, then launch.
      </p>
    </div>
  );
}
