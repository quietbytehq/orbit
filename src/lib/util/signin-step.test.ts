import { describe, expect, it } from "vitest";
import { isFinishing, SLOW_SIGN_IN_MS } from "./signin-step";

describe("isFinishing", () => {
  it("is false before the browser comes back", () => {
    expect(isFinishing(null)).toBe(false);
    expect(isFinishing({ step: "waitingForBrowser" })).toBe(false);
  });
  it("is true once the browser is done", () => {
    expect(isFinishing({ step: "finishingSetup" })).toBe(true);
    expect(isFinishing({ step: "answered", key: "config_type" })).toBe(true);
  });
  it("offers help after two minutes", () => {
    expect(SLOW_SIGN_IN_MS).toBe(120_000);
  });
});
