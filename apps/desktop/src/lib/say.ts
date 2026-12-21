const KEYS: Record<string, string> = {
  cmd: "⌘", command: "⌘", meta: "⌘", shift: "⇧", alt: "⌥", option: "⌥", ctrl: "⌃", control: "⌃",
  return: "↩", enter: "↩", escape: "esc", tab: "⇥", space: "space", delete: "⌫", backspace: "⌫",
  up: "↑", down: "↓", left: "←", right: "→",
};

/**
 * A few words for what the agent is doing, from `Action::describe`.
 * `null` when it is not worth showing (a wait).
 */
export function say(description: string): string | null {
  const [, verb, rest] = description.match(/^(\S+)\s*([\s\S]*)$/) ?? [null, "", ""];
  switch (verb) {
    case "wait":
    case "done:":
    case "ask:":
      return null;
    case "press":
      return rest.split("+").map((k) => KEYS[k.toLowerCase()] ?? (k.length === 1 ? k.toUpperCase() : k)).join(" ");
    case "type":
      return "Typing";
    case "scroll":
      return "Scrolling";
    case "drag":
      return "Dragging";
    case "menu":
      return rest.split(" > ").pop() || "Menu";
    case "focus":
      return `Switching to ${rest.replace(/^window /, "").replace(/^"|"$/g, "")}`;
    case "open": {
      if (rest.startsWith("app ")) return `Opening ${rest.slice(4)}`;
      try {
        return `Opening ${new URL(rest).hostname.replace(/^www\./, "") || "page"}`;
      } catch {
        return `Opening ${rest}`;
      }
    }
    case "click":
    case "double-click":
    case "triple-click":
    case "right-click":
    case "middle-click": {
      const name = rest.match(/"([^"]+)"/)?.[1];
      return name ? `Clicking ${name}` : "Clicking";
    }
    default:
      return description || null;
  }
}
