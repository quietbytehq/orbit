import { describe, expect, it } from "vitest";
import type { FieldDef } from "$lib/api/types";
import { canSendAnswer, initialAnswer, isCancelled } from "./signin";

const choice: FieldDef = {
  key: "config_type",
  label: "What do you want to connect?",
  help: "",
  kind: {
    kind: "choice",
    options: [
      { value: "onedrive", label: "My OneDrive" },
      { value: "search", label: "Search for a SharePoint site" },
    ],
  },
  required: true,
  default: null,
};

const text: FieldDef = { ...choice, key: "config_site_url", kind: { kind: "text" } };

describe("initialAnswer", () => {
  it("uses the default when there is one", () => {
    expect(initialAnswer({ ...choice, default: "search" })).toBe("search");
  });
  it("falls back to the first choice", () => {
    expect(initialAnswer(choice)).toBe("onedrive");
  });
  it("starts text questions empty", () => {
    expect(initialAnswer(text)).toBe("");
  });
});

describe("canSendAnswer", () => {
  it("needs text for required questions", () => {
    expect(canSendAnswer(text, "  ")).toBe(false);
    expect(canSendAnswer(text, "mysite")).toBe(true);
  });
  it("allows blank optional answers", () => {
    expect(canSendAnswer({ ...text, required: false }, "")).toBe(true);
  });
});

describe("isCancelled", () => {
  it("spots a cancelled sign-in", () => {
    expect(isCancelled({ kind: "cancelled", message: "The sign-in was cancelled." })).toBe(true);
  });
  it("treats other errors as errors", () => {
    expect(isCancelled({ kind: "rclone", message: "x" })).toBe(false);
    expect(isCancelled("x")).toBe(false);
    expect(isCancelled(null)).toBe(false);
  });
});
