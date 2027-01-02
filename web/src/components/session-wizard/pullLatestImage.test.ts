import { describe, expect, it } from "vitest";
import type { SandboxImageState, SandboxImageStatus } from "../../lib/api";
import { pullLatestOffer } from "./pullLatestImage";

const status = (
  over: Partial<Omit<SandboxImageStatus, keyof SandboxImageState>>,
  state: SandboxImageState = { state: "available", remote_digest: "sha256:b" },
): SandboxImageStatus => ({
  image: "sb:1",
  dismissed: false,
  checks_enabled: true,
  sandbox_in_use: false,
  pull_blocked: null,
  pull_command: "docker pull sb:1",
  pull: { state: "idle" },
  runtime: "docker",
  ...state,
  ...over,
});
const ON = { sandbox: true, structured: true };

describe("pullLatestOffer", () => {
  it.each<[string, Parameters<typeof pullLatestOffer>[0], typeof ON, ReturnType<typeof pullLatestOffer>]>([
    ["an update", status({}), ON, { checkedByDefault: true, command: null, running: null }],
    ["a dismissed update", status({ dismissed: true }), ON, { checkedByDefault: false, command: null, running: null }],
    [
      "pulls turned off",
      status({ pull_blocked: "disabled" }),
      ON,
      { checkedByDefault: true, command: "docker pull sb:1", running: null },
    ],
    [
      "CityHall",
      status({ pull_blocked: "cityhall" }),
      ON,
      { checkedByDefault: true, command: "docker pull sb:1", running: null },
    ],
    // A running download is offered over any local image, even after a dismiss, so Launch can wait.
    [
      "a download over the latest image",
      status(
        { dismissed: true, pull: { state: "running", phase: "downloading", layers_done: 3, layers_known: 7 } },
        { state: "current" },
      ),
      ON,
      {
        checkedByDefault: true,
        command: null,
        running: { phase: "downloading", done: 3, known: 7 },
      },
    ],
    [
      "a download while a check failed",
      status({ pull: { state: "running" } }, { state: "check_failed", error: "timeout" }),
      ON,
      { checkedByDefault: true, command: null, running: { phase: "downloading" } },
    ],
    [
      "a first pull's download, with no current image to start on",
      status({ pull: { state: "running", phase: "downloading" } }, { state: "unknown", reason: "not_pulled" }),
      ON,
      null,
    ],
    [
      "a gated download",
      status(
        { pull_blocked: "disabled", pull: { state: "running", phase: "downloading", layers_done: 3, layers_known: 7 } },
        { state: "current" },
      ),
      ON,
      null,
    ],
    ["Terminal view", status({}), { sandbox: true, structured: false }, null],
    ["the Sandbox off", status({}), { sandbox: false, structured: true }, null],
    ["the latest image", status({}, { state: "current" }), ON, null],
    ["an image not pulled yet", status({}, { state: "unknown", reason: "not_pulled" }), ON, null],
    ["a failed check", status({}, { state: "check_failed", error: "timeout" }), ON, null],
    ["an image that isn't configured", { error: "unknown_image" }, ON, null],
    ["no answer yet", undefined, ON, null],
    ["offline", null, ON, null],
  ])("%s", (_name, reply, where, offer) => {
    expect(pullLatestOffer(reply, where)).toEqual(offer);
  });
});
