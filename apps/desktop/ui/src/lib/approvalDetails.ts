/** Structured facts a tool attaches to its approval card (`approval_needed.details`). */

export interface SchedulePermission {
  /** `full`, `ask_first`, `mixed` or `read_only`. */
  level: string;
  allow: string[];
  ask: string[];
  deny: string[];
}

export interface PreviousSchedule {
  name: string;
  prompt: string;
  schedule: string;
  timezone: string;
}

export type ScheduleAction = "create" | "update" | "resume" | "pause" | "delete";

/** What the `schedule_*` tools ask approval for. */
export interface ScheduleApprovalDetails {
  action: ScheduleAction;
  name: string;
  /** The exact prompt that will run at every firing (empty for pause / delete). */
  prompt: string;
  /** Prompt length in characters (so a long prompt's size is obvious). */
  promptChars: number;
  /** For an update: what it is now. */
  previous: PreviousSchedule | null;
  /** Human-readable timing. */
  schedule: string;
  timezone: string;
  /** The next firing times (RFC 3339, user's timezone). */
  nextRuns: string[];
  permission: SchedulePermission | null;
}

const isObject = (v: unknown): v is Record<string, unknown> =>
  typeof v === "object" && v !== null && !Array.isArray(v);

const strings = (v: unknown): string[] =>
  Array.isArray(v) ? v.filter((x): x is string => typeof x === "string") : [];

export interface BrainApprovalDetails {
  path: string;
  content: string;
  sha256: string;
  sources: { id: string; revision: number; label: string }[];
}

/** Daemon-frozen content, rendered as text and never as HTML/instructions. */
export function brainDetails(details: unknown): BrainApprovalDetails | null {
  if (!isObject(details) || details.kind !== "knowledge_brain_write" ||
      typeof details.path !== "string" || typeof details.content !== "string" ||
      typeof details.sha256 !== "string" || !/^[a-f0-9]{64}$/.test(details.sha256) ||
      details.content.length > 65_536 || !Array.isArray(details.sources)) return null;
  const sources = details.sources.filter((source): source is { id: string; revision: number; label: string } =>
    isObject(source) && typeof source.id === "string" && typeof source.revision === "number" && typeof source.label === "string");
  if (sources.length !== details.sources.length || sources.length > 16) return null;
  return { path: details.path, content: details.content, sha256: details.sha256, sources };
}

/** Parse `details` of an approval; `null` when it is not a schedule card. */
export function scheduleDetails(details: unknown): ScheduleApprovalDetails | null {
  if (!isObject(details) || details.kind !== "schedule") return null;
  const action = details.action;
  if (
    action !== "create" &&
    action !== "update" &&
    action !== "resume" &&
    action !== "pause" &&
    action !== "delete"
  ) {
    return null;
  }
  const perm = details.permission;
  const prev = details.previous;
  const prompt = typeof details.prompt === "string" ? details.prompt : "";
  return {
    action,
    name: typeof details.name === "string" ? details.name : "",
    prompt,
    promptChars:
      typeof details.prompt_chars === "number" ? details.prompt_chars : [...prompt].length,
    previous: isObject(prev)
      ? {
          name: typeof prev.name === "string" ? prev.name : "",
          prompt: typeof prev.prompt === "string" ? prev.prompt : "",
          schedule: typeof prev.schedule === "string" ? prev.schedule : "",
          timezone: typeof prev.timezone === "string" ? prev.timezone : ""
        }
      : null,
    schedule: typeof details.schedule === "string" ? details.schedule : "",
    timezone: typeof details.timezone === "string" ? details.timezone : "",
    nextRuns: strings(details.next_runs),
    permission: isObject(perm)
      ? {
          level: typeof perm.level === "string" ? perm.level : "",
          allow: strings(perm.allow),
          ask: strings(perm.ask),
          deny: strings(perm.deny)
        }
      : null
  };
}

export interface EgressApprovalDetails {
  reason: string;
  read: string[];
  host: string;
  payload: string;
  payloadKind: string;
  payloadBytes?: number;
  reviewFullPayload: boolean;
  /** Lines in the text that would be sent. Absent on older events. */
  payloadLines?: number;
  /** Characters in the text that would be sent. Absent on older events. */
  payloadChars?: number;
  /** Non-printing characters shown in the payload as `<U+XXXX>`. */
  hiddenChars?: number;
  /** Stable code of why it asks (`egress`, `egress_executes`); absent on older daemons. */
  reasonCode?: string;
  /** The call also starts a program on the computer. */
  executes?: boolean;
}

/** Parse an egress card, including one nested beside a schedule card. */
export function egressDetails(details: unknown): EgressApprovalDetails | null {
  if (!isObject(details)) return null;
  const raw =
    details.kind === "egress"
      ? details
      : isObject(details.egress) && details.egress.kind === "egress"
        ? details.egress
        : null;
  if (!raw) return null;
  return {
    reason: typeof raw.reason === "string" ? raw.reason : "",
    read: strings(raw.read),
    host: typeof raw.host === "string" ? raw.host : "",
    payload: typeof raw.payload === "string" ? raw.payload : "",
    payloadKind: typeof raw.payload_kind === "string" ? raw.payload_kind : "body",
    payloadBytes: count(raw.payload_bytes),
    reviewFullPayload: raw.review_full_payload === true,
    payloadLines: count(raw.payload_lines),
    payloadChars: count(raw.payload_chars),
    hiddenChars: count(raw.hidden_chars),
    reasonCode: typeof raw.reason_code === "string" ? raw.reason_code : undefined,
    executes: raw.executes === true ? true : undefined
  };
}

export interface ComputerApprovalDetails {
  /** `pc`, `host` or `browser`. */
  kind: string;
  name: string;
  /** Immutable node id (a machine fingerprint for a real computer). */
  nodeId: string;
}

// Control, invisible and direction-override characters. A device label is
// chosen by a peer, so it is shown as one short plain line.
const HIDDEN_CLASS = /^[\p{Cc}\p{Cf}\p{Zl}\p{Zp}\p{Co}]$/u;
const HIDDEN_POINTS = new Set([0x34f, 0x115f, 0x1160, 0x17b4, 0x17b5, 0x2800, 0x3164, 0xffa0]);

function isHidden(ch: string): boolean {
  const cp = ch.codePointAt(0) ?? 0;
  return (
    HIDDEN_CLASS.test(ch) ||
    HIDDEN_POINTS.has(cp) ||
    (cp >= 0x180b && cp <= 0x180f) ||
    (cp >= 0xfe00 && cp <= 0xfe0f)
  );
}

function plain(value: unknown, max: number): string {
  if (typeof value !== "string") return "";
  const shown = [...value].filter((ch) => !isHidden(ch)).join("");
  return [...shown.replace(/DAEMON SUMMARY/g, "")].slice(0, max).join("").trim();
}

/**
 * The computer the daemon bound to this call (`details.computer_target`), for
 * a card whose headline is replaced by a schedule or egress body.
 */
export function computerDetails(details: unknown): ComputerApprovalDetails | null {
  if (!isObject(details) || !isObject(details.computer_target)) return null;
  const c = details.computer_target;
  const kind = plain(c.kind, 16);
  const name = plain(c.node_name, 80);
  const nodeId = plain(c.node_id, 80) || "local";
  if (!kind && !name && nodeId === "local") return null;
  return { kind, name, nodeId };
}

/** The run-scoped control grant a card offers, or explains it cannot (`details.control_grant`). */
export interface ControlGrantDetails {
  /** The daemon offers "This task: <program>" on this card. */
  offered: boolean;
  /** Stable reason code when it is not offered (`terminal`, `dialog`, ...). */
  refusal: string;
  program: string;
  imagePath: string;
  windowTitle: string;
}

/** Parse `details.control_grant`; `null` when the card has none. */
export function controlGrantDetails(details: unknown): ControlGrantDetails | null {
  if (!isObject(details) || !isObject(details.control_grant)) return null;
  const c = details.control_grant;
  const program = plain(c.program, 60);
  if (!program) return null;
  // The program path is shown whole or the task-wide option is not offered: a
  // path that hiding or cutting would change cannot be approved from this card.
  const rawPath = typeof c.image_path === "string" ? c.image_path : "";
  const wholePath = [...rawPath].filter((ch) => !isHidden(ch)).join("");
  // 1024 matches the daemon's limit, so a surface never offers what the daemon would not.
  const pathShownWhole = rawPath.trim() !== "" && [...rawPath].length <= 1024 && wholePath === rawPath;
  const title = plain(c.window_title, 1000);
  return {
    offered: c.offered === true && pathShownWhole,
    refusal: plain(c.refusal, 40),
    program,
    imagePath: wholePath,
    windowTitle: [...title].length > 80 ? `${[...title].slice(0, 80).join("")}... (cut)` : title
  };
}

function count(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

/** `2026-11-13T10:30:00+03:00` as `Fri 13 Nov, 10:30` in the offset it carries. */
export function formatFiring(rfc3339: string, locale?: string): string {
  const m = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})/.exec(rfc3339);
  if (!m) return rfc3339;
  // The wall-clock fields already are the user's local time: format them as UTC
  // so the browser's own timezone cannot shift them.
  const d = new Date(Date.UTC(+m[1], +m[2] - 1, +m[3], +m[4], +m[5]));
  const date = new Intl.DateTimeFormat(locale, {
    weekday: "short",
    day: "numeric",
    month: "short",
    timeZone: "UTC"
  }).format(d);
  return `${date}, ${m[4]}:${m[5]}`;
}

/** Approval becomes available only with the full view open and its end visible. */
export function payloadReviewComplete(
  expanded: boolean,
  view: { scrollTop: number; clientHeight: number; scrollHeight: number }
): boolean {
  return expanded && view.clientHeight > 0 &&
    view.scrollTop + view.clientHeight >= view.scrollHeight - 1;
}

/** App actions carry the complete JSON arguments; malformed cards cannot approve. */
export function appActionDetails(details: unknown) {
  if (!isObject(details) || details.kind !== "app_action" || !isObject(details.arguments) ||
      typeof details.app_name !== "string" || typeof details.action_slug !== "string" ||
      typeof details.version !== "string" || typeof details.class !== "string") return null;
  const compact = JSON.stringify(details.arguments);
  if (new TextEncoder().encode(compact).length > 32 * 1024) return null;
  // Preserve every value while making invisible/bidi characters visible as JSON escapes.
  const argumentsText = JSON.stringify(details.arguments, null, 2).replace(/[\p{Default_Ignorable_Code_Point}\p{Cf}\p{Zl}\p{Zp}\u2800]/gu,
    (c) => c.split("").map((unit) => "\\u" + unit.charCodeAt(0).toString(16).padStart(4, "0")).join(""));
  return { app: details.app_name, action: details.action_slug, version: details.version,
    class: details.class, argumentsText, count: [...argumentsText].length };
}

export type BotAction = "create" | "update" | "delete";

export interface BotFieldChange {
  /** Dotted path in the profile, e.g. `permissions.preset`. */
  field: string;
  from: string | null;
  to: string | null;
}

/** What the `bot_*` tools ask approval for: the complete resulting profile. */
export interface BotApprovalDetails {
  action: BotAction;
  name: string;
  persona: string;
  /** `provider/model` per role. */
  executor: string;
  planner: string;
  classifier: string;
  /** Preset name, or `custom` when the policy lists categories. */
  preset: string;
  toolsAllow: string[];
  toolsExclude: string[];
  color: string;
  /** Avatar as an image data URL (`data:image/...`), when set. */
  avatar: string | null;
  /** For an update: every field that changes. */
  changes: BotFieldChange[];
  /** The whole profile as JSON text (avatar bytes elided). */
  profileJson: string;
}

const text = (v: unknown): string => (typeof v === "string" ? v : "");

/** Parse `details` of an approval; `null` when it is not a bot card. */
export function botDetails(details: unknown): BotApprovalDetails | null {
  if (!isObject(details) || details.kind !== "bot") return null;
  const action = details.action;
  if (action !== "create" && action !== "update" && action !== "delete") return null;
  const profile = isObject(details.profile) ? details.profile : {};
  const bot = isObject(profile.bot) ? profile.bot : {};
  const models = isObject(profile.models) ? profile.models : {};
  const perms = isObject(profile.permissions) ? profile.permissions : {};
  const tools = isObject(profile.tools) ? profile.tools : {};
  const cats = isObject(perms.categories) ? Object.keys(perms.categories) : [];
  const avatar = typeof details.avatar === "string" && /^data:image\/(png|jpeg|gif|webp);base64,/.test(details.avatar)
    ? details.avatar
    : null;
  const changes = Array.isArray(details.changes)
    ? details.changes.filter(isObject).map((c) => ({
        field: text(c.field),
        from: typeof c.from === "string" ? c.from : null,
        to: typeof c.to === "string" ? c.to : null
      }))
    : [];
  return {
    action,
    name: text(details.name),
    persona: text(bot.persona),
    executor: text(models.executor),
    planner: text(models.planner),
    classifier: text(models.classifier),
    preset: cats.length > 0 ? "custom" : text(perms.preset).replace(/_/g, "-") || "inherited",
    toolsAllow: strings(tools.allow),
    toolsExclude: strings(tools.exclude),
    color: /^#[0-9a-fA-F]{6}$/.test(text(bot.color)) ? text(bot.color) : "",
    avatar,
    changes,
    profileJson: JSON.stringify(profile, null, 2)
  };
}

/** What "this chat" / "always for this bot" would remember for a card (`details.memory`). */
export interface MemoryOffer {
  kind: "origin" | "folder" | "command";
  /** The one target the rule would cover: a site, a folder or a command prefix. */
  pattern: string;
}

/** The daemon-derived memory target of an approval card, or `null` when none is offered. */
export function memoryOffer(details: unknown): MemoryOffer | null {
  if (!isObject(details) || !isObject(details.memory)) return null;
  const { kind, pattern } = details.memory;
  if (
    (kind !== "origin" && kind !== "folder" && kind !== "command") ||
    typeof pattern !== "string" ||
    pattern.length === 0 ||
    pattern.length > 400
  ) {
    return null;
  }
  // Text the daemon derived from model output: shown as plain text, with control and
  // direction characters removed so a target cannot disguise itself.
  const plain = pattern.replace(/[\p{Cc}\p{Cf}]/gu, "");
  return plain === pattern ? { kind, pattern } : null;
}

export interface MailWarning {
  code: string;
  text: string;
  addresses: string[];
  count: number;
  limit: number;
}

/** What `email_send` asks approval for: the exact mail, the code-added opt-out line and the guard warnings. */
export interface MailSendApprovalDetails {
  account: string;
  from: string;
  to: string[];
  cc: string[];
  bcc: string[];
  subject: string;
  /** The body as it will go out, opt-out line included. */
  body: string;
  optOutLine: boolean;
  warnings: MailWarning[];
  legalNotice: string | null;
  /** At least one warning: the approve button says "Send anyway". */
  sendAnyway: boolean;
}

/** Parse `details` of an approval; `null` when it is not an e-mail send card. */
export function mailSendDetails(details: unknown): MailSendApprovalDetails | null {
  if (!isObject(details) || details.kind !== "mail_send") return null;
  const warnings = Array.isArray(details.warnings)
    ? details.warnings.filter(isObject).map((w) => ({
        code: text(w.code),
        text: text(w.text),
        addresses: strings(w.addresses),
        count: typeof w.count === "number" ? w.count : 0,
        limit: typeof w.limit === "number" ? w.limit : 0
      }))
    : [];
  return {
    account: text(details.account),
    from: text(details.from),
    to: strings(details.to),
    cc: strings(details.cc),
    bcc: strings(details.bcc),
    subject: text(details.subject),
    body: text(details.body),
    optOutLine: details.opt_out_line === true,
    warnings,
    legalNotice: typeof details.legal_notice === "string" ? details.legal_notice : null,
    sendAnyway: warnings.length > 0
  };
}

/** What `image_generate` asks approval for: one paid image at a known price. */
export interface ImageGenerateApprovalDetails {
  model: string;
  /** The provider API host the call contacts. */
  host: string;
  /** Upper bound of the provider charge (USD). */
  costUsd: number;
  size: string | null;
  quality: string | null;
}

/** Parse `details` of an approval; `null` when it is not an image generation card. */
export function imageGenerateDetails(details: unknown): ImageGenerateApprovalDetails | null {
  if (!isObject(details) || details.kind !== "image_generate" ||
      typeof details.cost_usd !== "number" || !Number.isFinite(details.cost_usd) ||
      typeof details.host !== "string" || typeof details.model !== "string") return null;
  return {
    model: details.model,
    host: details.host,
    costUsd: details.cost_usd,
    size: typeof details.size === "string" ? details.size : null,
    quality: typeof details.quality === "string" ? details.quality : null
  };
}
