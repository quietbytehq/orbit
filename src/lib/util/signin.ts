import type { AppError, FieldDef } from "$lib/api/types";

/** The value a sign-in question starts with: its default, else the first choice, else empty. */
export function initialAnswer(field: FieldDef): string {
  if (field.default) return field.default;
  if (field.kind.kind === "choice") return field.kind.options[0]?.value ?? "";
  return "";
}

/** Whether an answer can be sent: required questions need something other than spaces. */
export function canSendAnswer(field: FieldDef, answer: string): boolean {
  return !field.required || answer.trim().length > 0;
}

/** A cancelled sign-in is the person's own choice, so the wizard shows no error for it. */
export function isCancelled(error: AppError | string | null): boolean {
  return typeof error === "object" && error !== null && error.kind === "cancelled";
}
