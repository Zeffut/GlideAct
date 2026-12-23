import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  AgentEvent,
  Config,
  MissingKeys,
  Permissions,
  Preference,
  ShownMark,
  UserCommand,
  VoiceEvent,
} from "./types";

export const api = {
  startTask: (goal: string) => invoke<void>("start_task", { goal }),
  send: (command: UserCommand) => invoke<void>("send_command", { command }),
  stop: () => invoke<void>("send_command", { command: { type: "stop" } }),
  voiceStart: () => invoke<void>("voice_start"),
  voiceStop: () => invoke<void>("voice_stop"),
  getConfig: () => invoke<Config>("get_config"),
  saveConfig: (config: Config) => invoke<void>("save_config", { config }),
  preferences: () => invoke<Preference[]>("preferences"),
  forgetPreference: (rule: string) => invoke<boolean>("forget_preference", { rule }),
  permissions: () => invoke<Permissions>("permissions"),
  requestPermissions: () => invoke<void>("request_permissions"),
  /** Stores an API key in the OS keychain under `name` (e.g. ANTHROPIC_API_KEY). */
  setSecret: (name: string, value: string) => invoke<void>("set_secret", { name, value }),
  hasSecret: (name: string) => invoke<boolean>("has_secret", { name }),
  missingKeys: () => invoke<MissingKeys>("missing_api_keys"),
  hideOverlay: () => invoke<void>("hide_overlay"),
  fitOverlay: (width: number, height: number) => invoke<void>("fit_overlay", { width, height }),
  focusOverlay: () => invoke<void>("focus_overlay"),
  openSettings: () => invoke<void>("open_settings"),
  marks: () => invoke<ShownMark[]>("marks"),
  clearMarks: () => invoke<void>("clear_screen_marks"),
};

export const onAgent = (f: (e: AgentEvent) => void): Promise<UnlistenFn> =>
  listen<AgentEvent>("agent", (e) => f(e.payload));
export const onVoice = (f: (e: VoiceEvent) => void): Promise<UnlistenFn> =>
  listen<VoiceEvent>("voice", (e) => f(e.payload));
export const onSummoned = (f: (missing: MissingKeys) => void): Promise<UnlistenFn> =>
  listen<MissingKeys>("summoned", (e) => f(e.payload));
export const onMark = (f: (m: ShownMark) => void): Promise<UnlistenFn> =>
  listen<ShownMark>("mark", (e) => f(e.payload));
export const onClearMarks = (f: () => void): Promise<UnlistenFn> => listen("clear_marks", () => f());
