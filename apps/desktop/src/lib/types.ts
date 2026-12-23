// Mirrors glide_core::events (serde tag = "type", snake_case).

export type Route = "fast_path" | "planner";
export type Phase = "observing" | "deciding" | "thinking" | "acting" | "listening";

export interface StepMetrics {
  step: number;
  observe_ms: number;
  judge_ms: number;
  first_action_ms: number;
  model_ms: number;
  act_ms: number;
  actions: number;
}

export type MarkShape = "circle" | "arrow" | "underline" | "marker" | "box" | "note";

/** Drawn over the screen; the rectangle is in screen points. */
export type Mark = {
  shape: MarkShape;
  x: number;
  y: number;
  width: number;
  height: number;
  label?: string;
  seconds: number;
};

/** A mark placed in the marks window. */
export type ShownMark = Mark & { id: number };

export type AgentEvent =
  | { type: "started"; goal: string }
  | { type: "phase"; phase: Phase }
  | { type: "thinking"; delta: string }
  | { type: "action"; step: number; description: string; route: Route }
  | { type: "action_failed"; description: string; error: string }
  | { type: "confirmation_required"; request_id: number; description: string; reason: string; purchase: boolean }
  | { type: "paused"; reason: string }
  | { type: "resumed" }
  | { type: "question"; question: string }
  | { type: "point_out"; mark: Mark }
  | { type: "clear_marks" }
  | { type: "preference_learned"; rule: string }
  | { type: "metrics"; metrics: StepMetrics }
  | { type: "finished"; summary: string; steps: number; elapsed_ms: number }
  | { type: "failed"; error: string }
  | { type: "stopped" };

export type UserCommand =
  | { type: "confirm"; request_id: number; approved: boolean }
  | { type: "redirect"; text: string }
  | { type: "speech"; text: string; done: boolean }
  | { type: "answer"; text: string }
  | { type: "pause" }
  | { type: "resume" }
  | { type: "stop" };

export type VoiceEvent =
  | { type: "level"; value: number }
  | { type: "speech_started" }
  | { type: "partial"; text: string }
  | { type: "final"; text: string }
  | { type: "error"; message: string }
  | { type: "stopped" };

export interface Preference {
  rule: string;
  corrections: number;
  learned: boolean;
}

export interface Permissions {
  accessibility: boolean;
  screen_recording: boolean;
  microphone: boolean;
}

export interface ProviderConfig {
  provider: "anthropic" | "openai-compatible";
  model: string;
  base_url?: string | null;
  api_key_env?: string | null;
  vision?: boolean | null;
  effort?: string | null;
  max_tokens: number;
}

export interface Config {
  planner: ProviderConfig;
  fast: {
    enabled: boolean;
    model: string;
    base_url: string;
    api_key_env: string;
    fast_path_min_confidence: number;
    risk_threshold: number;
    completion_threshold: number;
    timeout_ms: number;
    speculate: boolean;
  };
  voice: {
    enabled: boolean;
    stt: { engine: "local" | "api"; model_path: string; base_url: string; model: string; api_key_env?: string | null; language: string };
    vad_threshold: number;
    end_of_speech_ms: number;
  };
  agent: {
    max_steps: number;
    action_speed: "deliberate" | "balanced" | "fast";
    screenshots: "auto" | "always" | "never";
    max_screenshot_side: number;
    max_observation_lines: number;
    settle_ms: number;
    custom_instructions: string;
  };
  safety: { confirm_irreversible: boolean; blocked_apps: string[] };
  ui: { hotkey: string; push_to_talk: boolean };
}

/** Names of the API keys still to be entered. */
export type MissingKeys = { planner: string | null; voice: string | null };
