import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { AgentEvent, Config, Permissions, UserCommand, VoiceEvent } from "./types";

export const api = {
  startTask: (goal: string) => invoke<void>("start_task", { goal }),
  send: (command: UserCommand) => invoke<void>("send_command", { command }),
  stop: () => invoke<void>("send_command", { command: { type: "stop" } }),
  voiceStart: () => invoke<void>("voice_start"),
  voiceStop: () => invoke<void>("voice_stop"),
  getConfig: () => invoke<Config>("get_config"),
  saveConfig: (config: Config) => invoke<void>("save_config", { config }),
  permissions: () => invoke<Permissions>("permissions"),
  requestPermissions: () => invoke<void>("request_permissions"),
  /** Stores an API key in the OS keychain under `name` (e.g. ANTHROPIC_API_KEY). */
  setSecret: (name: string, value: string) => invoke<void>("set_secret", { name, value }),
  hasSecret: (name: string) => invoke<boolean>("has_secret", { name }),
  hideOverlay: () => invoke<void>("hide_overlay"),
  focusOverlay: () => invoke<void>("focus_overlay"),
  openSettings: () => invoke<void>("open_settings"),
};

export const onAgent = (f: (e: AgentEvent) => void): Promise<UnlistenFn> =>
  listen<AgentEvent>("agent", (e) => f(e.payload));
export const onVoice = (f: (e: VoiceEvent) => void): Promise<UnlistenFn> =>
  listen<VoiceEvent>("voice", (e) => f(e.payload));
export const onSummoned = (f: () => void): Promise<UnlistenFn> => listen("summoned", () => f());
