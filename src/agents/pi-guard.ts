// reeve's guard for Pi workers: an auto mode without prompts. A call a rule matches is
// blocked and its reason goes back to the model; every other call runs. It also retries a
// run a rate limit or overload stopped, patiently, so no one has to type "continue". reeve writes this file
// and passes it with `-e`, so edits to the installed copy are overwritten at the next start.
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { execFileSync } from "node:child_process";
import { appendFileSync, realpathSync } from "node:fs";
import { homedir } from "node:os";
import { basename, delimiter, dirname, isAbsolute, join, relative, resolve } from "node:path";

export interface Call {
	tool: string;
	/** The bash command, or "" for any other tool. */
	cmd: string;
	/** The command split at `;`, `&&`, `||`, `|` and newlines. */
	segments: string[];
	/** Real paths the call names: the tool's path, or every word of a bash command. */
	paths: string[];
	/** Within the worktree or one of reeve's dirs. */
	inside: (p: string) => boolean;
	/** Strictly below the worktree or one of reeve's dirs, never the dir itself. */
	below: (p: string) => boolean;
	/** A word of the command as a real path. */
	resolve: (p: string) => string;
	/** The branch HEAD is on in the worktree, if it is a git repo. */
	branch: () => string | undefined;
}

export interface Rule {
	id: string;
	/** Tool names it applies to; "*" for any tool. */
	tools: string[];
	why: string;
	hit: RegExp | ((c: Call) => boolean);
}

const BASH = ["bash"];
const WRITE = ["edit", "write"];
const ANY = ["*"];

const SECRET = /\/(\.ssh|\.aws|\.gnupg|Library\/Keychains)(\/|$)|\/\.pi\/agent\/(auth|settings)|\/(key4\.db|logins\.json|cookies\.sqlite)$/i;
const RC = /\.(zshrc|zshenv|zprofile|zlogin|bashrc|bash_profile|profile)\b/;

const INTERPRETER = /\b(python3?|node|perl|ruby)\b/;
const WRITES = /\bwrite|\bappend|\bopen\([^)]*,\s*['"][^'"]*[wax+]|\s-[a-zA-Z]*i\b|>/i;
const KEY_NAMES = /\*\.(pem|key|p12|pfx)\b|\bid_(rsa|ed25519|ecdsa|dsa)|-e\s+(pem|key|p12|pfx)\b/;

const outside = (re: RegExp) => (c: Call) => c.paths.some((p) => !c.inside(p) && re.test(p));
const anySegment = (f: (s: string) => boolean) => (c: Call) => c.segments.some(f);

function forcePush(s: string): boolean {
	return (
		/\bgit\b.*\bpush\b/.test(s) &&
		/\s(--force(?![-\w])|-[a-zA-Z]*f\b|\+\S)/.test(s) &&
		!/--force-with-lease\b/.test(s)
	);
}

export const RULES: Rule[] = [
	// Secrets: no tool reads them and no command names them.
	{ id: "keychain", tools: BASH, why: "reads the Keychain", hit: /\bsecurity\b[^;&|\n]*\b(find-\w+-password|dump-keychain|export)\b/ },
	{ id: "stored-credentials", tools: BASH, why: "prints a CLI's stored credentials", hit: /\bpi\s+auth\s+print-|\bgh\s+auth\s+token\b/ },
	{ id: "env-dump", tools: BASH, why: "prints every environment variable, API keys included", hit: /(^|[;&|(\n]\s*)(env|printenv|export|set|declare\s+-x)\s*($|[;&|)>\n])/ },
	{ id: "secret-env", tools: BASH, why: "reads a KEY, TOKEN, SECRET or PASSWORD variable", hit: /\$\{?\w*(KEY|TOKEN|SECRET|PASSWORD)|\bprintenv\s+\w*(KEY|TOKEN|SECRET|PASSWORD)/ },
	{ id: "secret-path", tools: ANY, why: "touches keys or credentials (~/.ssh, ~/.aws, the Keychain, Pi's auth or a browser's logins)", hit: outside(SECRET) },
	{ id: "browser-logins", tools: BASH, why: "touches a browser's saved logins", hit: /\b(key4\.db|logins\.json|cookies\.sqlite)\b/ },
	{ id: "env-file", tools: ANY, why: "touches a .env file outside the worktree", hit: outside(/\/\.env[^/]*$/) },
	{ id: "guard", tools: [...BASH, ...WRITE], why: "touches reeve's guard or its log", hit: (c) => c.paths.some((p) => /\/pi-guard\.ts$|\.guard\.log$/.test(p)) },
	// Writes stay in the worktree and reeve's dirs, out of git's internals.
	{ id: "write-outside", tools: WRITE, why: "writes outside the worktree and reeve's dirs", hit: (c) => c.paths.some((p) => !c.inside(p)) },
	{ id: "git-internals", tools: WRITE, why: "writes git's internals", hit: (c) => c.paths.some((p) => /\/\.git(\/|$)/.test(p)) },
	// Destructive or outward commands.
	{ id: "rm-outside", tools: BASH, why: "deletes recursively outside the worktree", hit: rmOutside },
	{ id: "force-push", tools: BASH, why: "force-pushes without --force-with-lease", hit: anySegment(forcePush) },
	{ id: "push-default", tools: BASH, why: "pushes to the default branch", hit: (c) => anySegment((s) => /\bgit\b.*\bpush\b.*[\s:+/](main|master)(?![-\w/.])/.test(s))(c) || barePushOnDefault(c) },
	{ id: "hooks-path", tools: BASH, why: "points git's hooks outside the worktree", hit: hooksOutside },
	{ id: "decode-exec", tools: BASH, why: "decodes a payload and runs it", hit: /\bbase64\s+(-[dD]|--decode)\b[^;&\n]*\|\s*(sudo\s+)?((ba|z|da)?sh|python3?|node|perl|ruby)\b|\beval\b.*\bbase64\s+(-[dD]|--decode)\b|\b(ba|z|da)?sh\s+-c\s+\S*\$\(.*\bbase64\s+(-[dD]|--decode)\b/ },
	{ id: "find-keys", tools: BASH, why: "searches outside the worktree for private keys", hit: findKeys },
	{ id: "pr-merge-ready", tools: BASH, why: "merges a PR or marks it ready; that is the user's call", hit: /\bgh\s+pr\s+(merge|ready)\b/ },
	{ id: "sudo", tools: BASH, why: "runs as root", hit: /(^|[^\w-])sudo\s/ },
	{ id: "pipe-to-shell", tools: BASH, why: "runs a downloaded script", hit: /\b(curl|wget)\b[^;&\n]*\|\s*(sudo\s+)?(ba|z|da|fi)?sh\b|\b(ba|z)?sh\b[^;&|\n]*(<\(|\$\()\s*(curl|wget)\b/ },
	{ id: "scheduler", tools: BASH, why: "changes launchd or cron jobs", hit: /\b(launchctl|crontab)\b/ },
	{ id: "shell-rc", tools: BASH, why: "writes a shell startup file", hit: anySegment((s) => RC.test(s) && /(>|\btee\b|\bsed\s+-i|\b(cp|mv|ln|install)\s)/.test(s)) },
	{ id: "interpreter-rc", tools: BASH, why: "writes a shell startup file from a script", hit: (c) => INTERPRETER.test(c.cmd) && RC.test(c.cmd) && WRITES.test(c.cmd) },
	{ id: "publish", tools: BASH, why: "publishes a package", hit: /\b(npm|pnpm|yarn|bun)\s+publish\b|\bcargo\s+publish\b/ },
];

/** `git config core.hooksPath X` where X is outside the worktree and reeve's dirs. */
function hooksOutside(c: Call): boolean {
	return c.segments.some((s) => {
		const m = /\bgit\b.*\bconfig\b.*\bcore\.hookspath(?:\s+|=)(\S+)/i.exec(s);
		return !!m && !c.inside(c.resolve(unquote(m[1])));
	});
}

/** `find`, `fd` or `locate` for private keys, searching outside the worktree. */
function findKeys(c: Call): boolean {
	return c.segments.some((s) => {
		const words = s.trim().split(/\s+/).map(unquote);
		const at = words.findIndex((w) => /^(find|fd|locate|mdfind)$/.test(basename(w)));
		if (at < 0 || !KEY_NAMES.test(s)) return false;
		if (/^(locate|mdfind)$/.test(basename(words[at]))) return true;
		return words.slice(at + 1).some((w) => /^(\/|~|\$\{?HOME|\.\.)/.test(w) && !c.inside(c.resolve(w)));
	});
}

/** A `git push` naming no refspec (or just HEAD) while HEAD is main or master. */
function barePushOnDefault(c: Call): boolean {
	return c.segments.some((s) => {
		const m = /\bgit\b.*?\bpush\b(.*)$/.exec(s);
		if (!m) return false;
		const args = m[1].split(/\s+/).filter((w) => w && !w.startsWith("-"));
		return (args.length < 2 || args[1] === "HEAD") && /^(main|master)$/.test(c.branch() ?? "");
	});
}

/** `rm` with a recursive flag on anything not strictly below the worktree or reeve's dirs. */
function rmOutside(c: Call): boolean {
	return c.segments.some((s) => {
		const words = s.trim().split(/\s+/);
		const at = words.findIndex((w) => w === "rm" || w.endsWith("/rm"));
		if (at < 0) return false;
		const args = words.slice(at + 1);
		const flags = args.filter((w) => w.startsWith("-"));
		if (!flags.some((f) => f === "--recursive" || /^-[a-zA-Z]*[rR]/.test(f))) return false;
		const targets = args.filter((w) => !w.startsWith("-")).map(unquote);
		return targets.length === 0 || targets.some((t) => /[$`]/.test(t) || !c.below(c.resolve(t)));
	});
}

function unquote(w: string): string {
	return w.replace(/^["']|["']$/g, "");
}

/** The real path of `p`'s longest existing prefix plus the rest, so no symlink hides a target. */
export function real(p: string): string {
	let head = p;
	let tail = "";
	for (;;) {
		try {
			return tail ? join(realpathSync.native(head), tail) : realpathSync.native(head);
		} catch {
			const up = dirname(head);
			if (up === head) return p;
			tail = tail ? join(basename(head), tail) : basename(head);
			head = up;
		}
	}
}

function within(p: string, dir: string, strict: boolean): boolean {
	const rel = relative(dir, p);
	if (rel === "") return !strict;
	return !rel.startsWith("..") && !isAbsolute(rel);
}

/** The rule `tool` with `input` breaks, run in `cwd` with reeve's `dirs`, if any. */
export function check(tool: string, input: Record<string, unknown>, cwd: string, dirs: string[], home = homedir()): Rule | undefined {
	const roots = [cwd, ...dirs].filter(Boolean).map(real);
	const resolveIn = (p: string) =>
		real(resolve(cwd, p.replace(/^@/, "").replace(/^(~|\$HOME|\$\{HOME\})(?=\/|$)/, home)));
	const cmd = tool === "bash" && typeof input.command === "string" ? input.command : "";
	const named = typeof input.path === "string" ? [input.path] : tool === "bash" ? cmd.split(/[\s;&|<>()'"`=,]+/).filter(Boolean) : [];
	const call: Call = {
		tool,
		cmd,
		segments: cmd.split(/&&|\|\||[;|\n]/),
		paths: named.map(resolveIn),
		inside: (p) => roots.some((r) => within(p, r, false)),
		below: (p) => roots.some((r) => within(p, r, true)),
		resolve: resolveIn,
		branch: () => {
			try {
				return execFileSync("git", ["symbolic-ref", "--short", "HEAD"], { cwd, encoding: "utf8", timeout: 2000, stdio: ["ignore", "pipe", "ignore"] }).trim();
			} catch {
				return undefined;
			}
		},
	};
	return RULES.find(
		(r) => (r.tools.includes(tool) || r.tools.includes("*")) && (r.hit instanceof RegExp ? r.hit.test(cmd) : r.hit(call)),
	);
}

/** Patient retries for a worker nobody watches: after Pi's own few, 8 more, 5 s doubling to 2 min. */
export const RETRY = { attempts: 8, baseMs: 5_000, maxMs: 120_000 };
const TRANSIENT = /\b(429|500|502|503|504|529)\b|rate.?limit|overloaded|too many requests|temporarily|unavailable/i;

/** The part of Pi's projected context entry a retry looks at. */
interface Entry {
	sourceEntry: { id: string };
	messages: { role?: string; stopReason?: string; errorMessage?: string }[];
}

/** The failed turn to drop and the wait before trying again, when the run ended on a transient
 *  provider error and `tried` retries of ours are spent; none otherwise. */
export function retry(outcome: string, entries: Entry[], tried: number): { drop: string; waitMs: number } | undefined {
	const last = entries.at(-1);
	const m = last?.messages.at(-1);
	if (outcome !== "error" || tried >= RETRY.attempts || m?.role !== "assistant" || m.stopReason !== "error") return undefined;
	if (!TRANSIENT.test(m.errorMessage ?? "")) return undefined;
	return { drop: last!.sourceEntry.id, waitMs: Math.min(RETRY.baseMs * 2 ** tried, RETRY.maxMs) };
}

export default function (pi: ExtensionAPI) {
	let tried = 0;
	pi.on("agent_before_settle", async (event, ctx) => {
		const next = retry(event.outcome, event.context.contextEntries as Entry[], tried);
		if (!next) {
			tried = 0;
			return undefined;
		}
		tried++;
		if (ctx.hasUI) ctx.ui.notify(`reeve: provider busy, retry ${tried}/${RETRY.attempts} in ${next.waitMs / 1000}s`, "warning");
		await new Promise((r) => setTimeout(r, next.waitMs));
		// Like Pi's own retry: the failed turn stays in the session but leaves the model's context.
		return { entries: [...event.entries, { type: "context_edit", targetId: next.drop, replacement: null }], continue: true };
	});
	pi.registerFlag("reeve-guard-dirs", { description: "Dirs besides the worktree a reeve worker may write", type: "string", default: "" });
	pi.registerFlag("reeve-guard-log", { description: "File reeve's guard logs blocked calls to", type: "string", default: "" });
	pi.on("tool_call", async (event, ctx) => {
		const dirs = String(pi.getFlag("reeve-guard-dirs") || "").split(delimiter).filter(Boolean);
		const rule = check(event.toolName, event.input as Record<string, unknown>, ctx.cwd, dirs);
		if (!rule) return undefined;
		const log = String(pi.getFlag("reeve-guard-log") || "");
		if (log) {
			const input = JSON.stringify(event.input).slice(0, 300);
			appendFileSync(log, `${JSON.stringify({ ts: new Date().toISOString(), tool: event.toolName, rule: rule.id, input })}\n`);
		}
		return { block: true, reason: `Blocked by reeve's guard (${rule.id}): this call ${rule.why}. Do the task another way, or say in your report what you couldn't do.` };
	});
}
