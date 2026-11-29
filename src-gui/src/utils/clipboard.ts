import { writeText } from "@tauri-apps/plugin-clipboard-manager";

/**
 * Copies through both the webview and the native clipboard.
 * Each one is unavailable in some environments, so one success is enough.
 * Rejects only if both fail.
 */
export async function copyToClipboard(text: string): Promise<void> {
  await Promise.any([navigator.clipboard.writeText(text), writeText(text)]);
}
