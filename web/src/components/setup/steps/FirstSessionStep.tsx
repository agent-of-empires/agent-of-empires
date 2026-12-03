import { Section } from "../ui";

interface Props {
  goal: string;
  onGoalChange: (goal: string) => void;
  /** Where the session starts, when the TUI welcome or a Project already says. */
  projectPath: string | null;
  /** No repo is set up, so the session starts in a scratch folder. */
  scratch: boolean;
  /** Agent hooks are approved; only the Daemon host can approve them. */
  hooksApproved: boolean;
  /** Start session is saving; the goal it sends is already fixed. */
  disabled?: boolean;
}

export function FirstSessionStep({ goal, onGoalChange, projectPath, scratch, hooksApproved, disabled }: Props) {
  return (
    <div className="flex flex-col gap-6">
      <Section title="What do you want to get done first?">
        <textarea
          aria-label="What do you want to get done first?"
          value={goal}
          onChange={(e) => onGoalChange(e.target.value)}
          disabled={disabled}
          rows={3}
          placeholder="For example: fix the flaky login test"
          className="w-full rounded-md border border-surface-700 bg-surface-900 px-3 py-2 text-sm text-text-primary placeholder:text-text-dim focus:border-brand-600 focus:outline-none"
        />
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
        Start session opens the new-session form with this as its first prompt. Check the agent and options there, then
        launch. Leave it blank to start without a prompt.
      </p>
    </div>
  );
}
