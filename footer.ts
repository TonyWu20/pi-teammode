/**
 * Starship-inspired custom footer with:
 *   📁 truncated cwd
 *    git branch + status
 *   👥 team status (if active)
 *   Model name
 *
 * Catppuccin Macchiato palette via ANSI truecolor.
 */

import type { ExtensionContext } from "@earendil-works/pi-coding-agent";

// ── Catppuccin Macchiato palette ──────────────────────────

const C = {
  directory: "#8aadf4",
  directoryBg: "#24273a",
  gitBranch: "#ed8796",
  gitStatus: "#f0c6c6",
  gitBg: "#363a4f",
  model: "#c6a0f6",
  modelBg: "#24273a",
  team: "#a6da95",
  teamBg: "#363a4f",
  separator: "#6e738d",
  cwdBg: "#363a4f",
  surface: "#24273a",
};

function ansi(fg: string, bgColor: string | null, text: string): string {
  const [r, g, b] = hexToRgb(fg);
  if (bgColor) {
    const [br, bgg, bb] = hexToRgb(bgColor);
    return `\x1b[38;2;${r};${g};${b}m\x1b[48;2;${br};${bgg};${bb}m${text}\x1b[0m`;
  }
  return `\x1b[38;2;${r};${g};${b}m${text}\x1b[0m`;
}

function hexToRgb(hex: string): [number, number, number] {
  const h = hex.replace("#", "");
  return [
    parseInt(h.slice(0, 2), 16),
    parseInt(h.slice(2, 4), 16),
    parseInt(h.slice(4, 6), 16),
  ];
}

function segment(fg: string, bgColor: string, icon: string, text: string): string {
  return ansi(fg, bgColor, ` ${icon} ${text} `);
}

function sep(): string {
  return ansi(C.separator, C.surface, "\ue0b0"); // Powerline arrow
}

// ── Build footer ──────────────────────────────────────────

export function createFooter(ctx: ExtensionContext) {
  ctx.ui.setFooter((_tui, _theme, footerData) => {
    let gitBranch: string | null = null;
    try {
      gitBranch = footerData.getGitBranch();
    } catch (err) {
      console.debug("teammode: git branch detection failed:", err);
    }

    const dispose = footerData.onBranchChange(() => {
      _tui.requestRender();
    });

    return {
      invalidate() {},
      render(_width: number): string[] {
        const parts: string[] = [];

        // CWD — truncate to last 2 segments
        const cwd = ctx.cwd;
        const home = process.env.HOME || "/home/user";
        let displayCwd = cwd.replace(home, "~");
        const segs = displayCwd.split("/");
        if (segs.length > 2) {
          displayCwd = "…/" + segs.slice(-2).join("/");
        }
        parts.push(segment(C.directory, C.directoryBg, "📁", displayCwd));
        parts.push(sep());

        // Git branch
        if (gitBranch) {
          parts.push(segment(C.gitBranch, C.gitBg, "\uf418", gitBranch));
          parts.push(sep());
        }

        // Team status — read from extension statuses
        const statuses = footerData.getExtensionStatuses();
        const teamStatus = statuses.get("teammode");
        if (teamStatus) {
          parts.push(segment(C.team, C.teamBg, "👥", teamStatus));
          parts.push(sep());
        }

        // Model
        if (ctx.model) {
          parts.push(segment(C.model, C.modelBg, "🧠", ctx.model.id));
        }

        return [parts.join("")];
      },
      dispose,
    };
  });
}

/** Restore default footer */
export function removeFooter(ctx: ExtensionContext): void {
  ctx.ui.setFooter(undefined);
}
