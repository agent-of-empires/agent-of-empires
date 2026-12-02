// @vitest-environment jsdom
import { beforeEach, expect, it, vi } from "vitest";

const auth = vi.hoisted(() => ({ token: null as string | null, secret: "sec" as string | null }));
vi.mock("../../lib/token", () => ({ getToken: () => auth.token }));
vi.mock("../../lib/deviceBinding", () => ({
  getOrCreateDeviceBindingSecret: () => {
    if (auth.secret === null) throw new Error("no storage");
    return auth.secret;
  },
}));

import { acpSocketProtocols } from "./useAcpConnection";

beforeEach(() => {
  auth.token = null;
  auth.secret = "sec";
});

it.each<[string, string | null, string | null, string[]]>([
  ["token and secret", "tok", "sec", ["aoe-auth", "tok", "aoe-device.sec"]],
  ["no token", null, "sec", ["aoe-auth", "aoe-device.sec"]],
  ["device binding unavailable", "tok", null, ["aoe-auth", "tok"]],
])("acpSocketProtocols with %s", (_label, token, secret, expected) => {
  auth.token = token;
  auth.secret = secret;
  expect(acpSocketProtocols()).toEqual(expected);
});
