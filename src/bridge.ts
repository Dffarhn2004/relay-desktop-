import { invoke as tauriInvoke } from "@tauri-apps/api/core";
import type { InvokeFn } from "./types";

const hasTauriBridge = () =>
  typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

export const invoke: InvokeFn = async (command, args) => {
  if (!hasTauriBridge()) {
    throw new Error("Relay's desktop backend is not available in this preview.");
  }
  return tauriInvoke(command, args);
};

export const friendlyError = (error: unknown) => {
  if (typeof error === "string" && error.trim()) return error;
  if (error instanceof Error) return error.message;
  return "The request failed. Check the app log and try again.";
};
