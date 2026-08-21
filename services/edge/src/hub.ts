/**
 * The control plane, as one Durable Object.
 *
 * Device records, pairing sessions, presence sockets and signaling are a
 * single consistent state machine — a pairing cannot be recorded without the
 * devices it is between, `/v1/computers` is a join across all of them, and
 * claiming a code has to be atomic against every other claim. One object gives
 * that for free. It is the same logic as `services/api`, which is the
 * reference implementation and where the behaviour is tested against real
 * devices; this is the deployment.
 *
 * Durable storage holds what must survive eviction: devices, pairings, pairing
 * sessions (an enrollment lives half an hour, far longer than the object
 * does), and signaling sessions. Everything else is live by definition —
 * presence *is* an open socket — and is recovered from the hibernatable
 * WebSockets themselves rather than kept in memory.
 */

import { DurableObject } from "cloudflare:workers";
import { ApiError, json } from "./errors";
import { variantName, decode as decodeCbor } from "./cbor";
import { generateEnrollCode, generatePairingCode, parseEnrollCode, parsePairingCode } from "./codes";

// Mirrors `stream_pairing::registry`.
const CODE_TTL_MS = 180_000;
const ENROLL_TTL_MS = 1_800_000;
const CLAIMED_TTL_MS = 120_000;
/** A signaling session is answered within seconds or not at all. */
const SIGNAL_TTL_MS = 120_000;
/** `DeviceAuth` nonces, kept well past the ±60 s freshness window. */
const NONCE_TTL_MS = 300_000;
const MAX_FAILURES_PER_MINUTE = 5;
/** Sweep cadence for expired sessions; nothing depends on its precision. */
const SWEEP_MS = 600_000;
/** A host that has not pinged in three intervals is treated as gone. */
const PRESENCE_IDLE_MS = 70_000;

type Flow = "host_code" | "enrollment";
type DeviceKind = "host" | "client";

interface DeviceRecord {
  id: string;
  name: string;
  platform: string;
  kind: DeviceKind;
  version: string;
  registered_at: number;
  last_seen: number;
}

interface Session {
  id: string;
  flow: Flow;
  /** The device that issued the code. */
  initiator: string;
  /** The device that claimed it, once one has. */
  peer: string | null;
  code: string | null;
  created: number;
  claimed_at: number | null;
  /**
   * Which sides have reported `Done`. Kept on the session rather than on the
   * socket, because a peer that finishes hangs up: the Rust host sends its
   * identity and `Done` together and drops the connection, so a flag stored on
   * its socket is gone by the time the other side's `Done` arrives, and the
   * pairing would never be recorded.
   */
  host_done: boolean;
  client_done: boolean;
}

interface SignalSession {
  id: string;
  client: string;
  host: string;
  host_candidates: unknown | null;
  accepted: boolean | null;
  created: number;
}

/** Per-socket metadata, serialized so it survives hibernation. */
interface PresenceAttachment {
  device: string;
  name: string;
  platform: string;
  caps: unknown;
  lastSeenAt: number;
}
interface MailboxAttachment {
  session: string;
  role: "host" | "client";
  device: string;
}

export interface Env {
  HUB: DurableObjectNamespace<Hub>;
  RELEASE_BASE: string;
}

/** What the Worker vouches for, having already checked the signature. */
interface Caller {
  device: string;
  nonce: string;
  /** Public origin of this request, for composing install commands. */
  origin: string;
}

export class Hub extends DurableObject<Env> {
  /** Replayed-nonce guard. Live state: losing it on eviction only reopens a
   *  five-minute window that the freshness check already bounds to one. */
  private nonces = new Map<string, number>();
  /** Failed-claim counters, per claiming device. */
  private failures = new Map<string, { count: number; since: number }>();
  /** Long-poll waiters, by topic. */
  private waiters = new Map<string, Set<() => void>>();

  // ------------------------------------------------------------- plumbing

  private wake(topic: string): void {
    const set = this.waiters.get(topic);
    if (!set) return;
    this.waiters.delete(topic);
    for (const f of set) f();
  }

  /** Resolve when `topic` fires or `ms` elapses, whichever is first. */
  private async waitFor(topic: string, ms: number): Promise<void> {
    if (ms <= 0) return;
    await new Promise<void>((resolve) => {
      let done = false;
      const finish = () => {
        if (done) return;
        done = true;
        resolve();
      };
      let set = this.waiters.get(topic);
      if (!set) this.waiters.set(topic, (set = new Set()));
      set.add(finish);
      setTimeout(finish, ms);
    });
  }

  private async ensureSweep(): Promise<void> {
    if ((await this.ctx.storage.getAlarm()) === null) {
      await this.ctx.storage.setAlarm(Date.now() + SWEEP_MS);
    }
  }

  /** Drop what has expired. Correctness never depends on this having run —
   *  every read re-checks expiry — it only keeps storage from growing. */
  async alarm(): Promise<void> {
    const now = Date.now();
    const sessions = await this.ctx.storage.list<Session>({ prefix: "sess:" });
    for (const [key, s] of sessions) {
      if (expired(s, now)) await this.dropSession(s, key);
    }
    const signals = await this.ctx.storage.list<SignalSession>({ prefix: "sig:" });
    for (const [key, s] of signals) {
      if (now - s.created > SIGNAL_TTL_MS) await this.ctx.storage.delete(key);
    }
    for (const [k, exp] of this.nonces) if (exp < now) this.nonces.delete(k);
    await this.ctx.storage.setAlarm(now + SWEEP_MS);
  }

  private async dropSession(s: Session, key = `sess:${s.id}`): Promise<void> {
    await this.ctx.storage.delete(key);
    if (s.code) await this.ctx.storage.delete(`code:${s.code}`);
    await this.ctx.storage.delete([`pend:${s.id}:host`, `pend:${s.id}:client`]);
  }

  // --------------------------------------------------------------- devices

  private device(id: string): Promise<DeviceRecord | undefined> {
    return this.ctx.storage.get<DeviceRecord>(`dev:${id}`);
  }

  private async requireDevice(id: string, kind: DeviceKind, action: string): Promise<DeviceRecord> {
    const rec = await this.device(id);
    if (!rec) throw ApiError.badRequest(`register before ${action}`);
    if (rec.kind !== kind) {
      throw ApiError.forbidden(kind === "client" ? "only a client can do that" : "only a host can do that");
    }
    return rec;
  }

  private async summary(id: string, fallback: string) {
    const rec = await this.device(id);
    return { device_id: id, name: rec?.name ?? fallback, platform: rec?.platform ?? "" };
  }

  // ------------------------------------------------------------ presence

  /** The live presence socket for a device, if it has one. */
  private presenceSocket(device: string): WebSocket | undefined {
    return this.ctx.getWebSockets(`pdev:${device}`)[0];
  }

  private presenceOf(device: string): PresenceAttachment | undefined {
    const ws = this.presenceSocket(device);
    return ws ? (ws.deserializeAttachment() as PresenceAttachment) : undefined;
  }

  private sendPresence(device: string, msg: unknown): boolean {
    const ws = this.presenceSocket(device);
    if (!ws) return false;
    try {
      ws.send(JSON.stringify(msg));
      return true;
    } catch {
      return false;
    }
  }

  // ---------------------------------------------------------------- routing

  override async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const caller: Caller = {
      device: request.headers.get("x-stream-device")!,
      nonce: request.headers.get("x-stream-nonce")!,
      origin: request.headers.get("x-stream-origin")!,
    };
    try {
      // Replay check lives here because it needs single-threaded state; the
      // signature and freshness were already verified in the Worker.
      const now = Date.now();
      for (const [k, exp] of this.nonces) if (exp < now) this.nonces.delete(k);
      if (this.nonces.has(caller.nonce)) throw ApiError.unauthorized("replayed authentication nonce");
      this.nonces.set(caller.nonce, now + NONCE_TTL_MS);

      await this.ensureSweep();
      return await this.route(request, url, caller);
    } catch (e) {
      if (e instanceof ApiError) return e.response();
      console.error("hub error", e);
      return new ApiError(500, "internal", "internal error").response();
    }
  }

  private async route(request: Request, url: URL, caller: Caller): Promise<Response> {
    const path = url.pathname;
    const method = request.method;
    const seg = path.split("/").filter(Boolean); // ["v1", ...]

    if (path === "/v1/devices/register" && method === "POST") return this.register(request, caller);
    if (path === "/v1/devices/me") {
      if (method === "GET") {
        const rec = await this.device(caller.device);
        if (!rec) throw ApiError.notFound("not registered");
        return json(rec);
      }
      if (method === "DELETE") return this.unregister(caller);
    }

    if (path === "/v1/enroll/start" && method === "POST") return this.enrollStart(caller);
    if (path === "/v1/enroll/claim" && method === "POST") return this.enrollClaim(request, caller);
    if (seg[0] === "v1" && seg[1] === "enroll" && seg.length === 3) {
      if (method === "GET") return this.enrollStatus(seg[2]!, url, caller);
      if (method === "DELETE") return this.enrollCancel(seg[2]!, caller);
    }

    if (path === "/v1/pair/start" && method === "POST") return this.pairStart(caller);
    if (path === "/v1/pair/claim" && method === "POST") return this.pairClaim(request, caller);
    if (seg[0] === "v1" && seg[1] === "pair" && seg[3] === "ws" && method === "GET") {
      return this.mailboxSocket(seg[2]!, url, caller);
    }
    if (seg[0] === "v1" && seg[1] === "pair" && seg.length === 3 && method === "DELETE") {
      return this.pairCancel(seg[2]!, caller);
    }

    if (path === "/v1/presence/ws" && method === "GET") return this.presenceSocketUpgrade(request, caller);
    if (path === "/v1/computers" && method === "GET") return this.computers(url, caller);
    if (path === "/v1/sessions" && method === "POST") return this.sessionCreate(request, caller);
    if (seg[0] === "v1" && seg[1] === "sessions" && seg.length === 3 && method === "GET") {
      return this.sessionGet(seg[2]!, url, caller);
    }
    if (path === "/v1/relay/info" && method === "GET") {
      // Honest 404: this deployment has no relay, and sessions say so by
      // omitting it. A placeholder here would be a lie peers act on.
      throw ApiError.notFound("this deployment has no relay; sessions are direct-only");
    }
    throw ApiError.notFound("no such endpoint");
  }

  // --------------------------------------------------------------- devices

  private async register(request: Request, caller: Caller): Promise<Response> {
    const body = await readJson(request);
    const kind = body["kind"];
    if (kind !== "host" && kind !== "client") throw ApiError.badRequest("kind must be host or client");
    const now = Math.floor(Date.now() / 1000);
    const existing = await this.device(caller.device);
    const rec: DeviceRecord = {
      id: caller.device,
      name: String(body["name"] ?? "Device").slice(0, 128),
      platform: String(body["platform"] ?? "").slice(0, 64),
      kind,
      version: String(body["version"] ?? "").slice(0, 64),
      registered_at: existing?.registered_at ?? now,
      last_seen: now,
    };
    await this.ctx.storage.put(`dev:${caller.device}`, rec);
    // A rename shows up in every paired phone's list, which polls presence.
    this.wake("presence");
    return json({ device_id: caller.device });
  }

  private async unregister(caller: Caller): Promise<Response> {
    await this.ctx.storage.delete(`dev:${caller.device}`);
    const pairings = await this.ctx.storage.list<{ client: string; host: string }>({ prefix: "pair:" });
    for (const [key, p] of pairings) {
      if (p.client === caller.device || p.host === caller.device) await this.ctx.storage.delete(key);
    }
    this.wake("presence");
    return new Response(null, { status: 204 });
  }

  // -------------------------------------------------------------- sessions

  private async loadSession(id: string): Promise<Session | null> {
    const s = await this.ctx.storage.get<Session>(`sess:${id}`);
    if (!s) return null;
    if (expired(s, Date.now())) {
      await this.dropSession(s);
      return null;
    }
    return s;
  }

  /** Open a session, dropping the initiator's previous open one in this flow. */
  private async openSession(flow: Flow, initiator: string, code: string): Promise<Session> {
    const existing = await this.ctx.storage.list<Session>({ prefix: "sess:" });
    for (const [key, s] of existing) {
      if (s.initiator === initiator && s.flow === flow && s.peer === null) await this.dropSession(s, key);
    }
    const s: Session = {
      id: randomHex(16),
      flow,
      initiator,
      peer: null,
      code,
      created: Date.now(),
      claimed_at: null,
      host_done: false,
      client_done: false,
    };
    await this.ctx.storage.put(`sess:${s.id}`, s);
    await this.ctx.storage.put(`code:${code}`, s.id);
    return s;
  }

  private recordFailure(device: string): void {
    const now = Date.now();
    const e = this.failures.get(device);
    if (!e || now - e.since >= 60_000) this.failures.set(device, { count: 1, since: now });
    else e.count += 1;
  }

  private rateLimited(device: string): boolean {
    const e = this.failures.get(device);
    return !!e && Date.now() - e.since < 60_000 && e.count >= MAX_FAILURES_PER_MINUTE;
  }

  /** Claim a code for `flow`. Mirrors `PairingRegistry::claim_inner`. */
  private async claimCode(code: string, flow: Flow, claimer: string): Promise<Session> {
    if (this.rateLimited(claimer)) throw ApiError.rateLimited("too many attempts; wait a minute");
    const id = await this.ctx.storage.get<string>(`code:${code}`);
    if (!id) {
      this.recordFailure(claimer);
      throw ApiError.notFound("that code is not valid (it may have expired)");
    }
    const s = await this.loadSession(id);
    if (!s) {
      this.recordFailure(claimer);
      throw ApiError.notFound("that code is not valid (it may have expired)");
    }
    // A code from the other flow is not this caller's to claim, and neither is
    // its own. Both are reported as unknown so probing reveals nothing.
    if (s.flow !== flow || s.initiator === claimer) {
      this.recordFailure(claimer);
      throw ApiError.notFound("that code is not valid (it may have expired)");
    }
    if (s.peer !== null) throw ApiError.conflict("that code was already used");

    s.peer = claimer;
    s.claimed_at = Date.now();
    await this.ctx.storage.put(`sess:${s.id}`, s);
    // Single use: the secret stops working the moment it is spent.
    await this.ctx.storage.delete(`code:${code}`);
    s.code = null;
    await this.ctx.storage.put(`sess:${s.id}`, s);
    return s;
  }

  // ------------------------------------------------------------ enrollment

  private async enrollStart(caller: Caller): Promise<Response> {
    await this.requireDevice(caller.device, "client", "enrolling");
    const code = generateEnrollCode();
    const s = await this.openSession("enrollment", caller.device, code);
    this.wake(`enroll:${s.id}`);
    return json({
      enroll_id: s.id,
      code,
      expires_in_secs: ENROLL_TTL_MS / 1000,
      install: {
        unix: `curl -fsSL ${caller.origin}/i | sh -s -- ${code}`,
        // No Windows host backend exists, so there is nothing to install.
        windows: null,
      },
    });
  }

  private async enrollClaim(request: Request, caller: Caller): Promise<Response> {
    await this.requireDevice(caller.device, "host", "claiming");
    const body = await readJson(request);
    const code = parseEnrollCode(String(body["code"] ?? ""));
    if (!code) throw ApiError.badRequest("malformed enrollment code");
    const s = await this.claimCode(code, "enrollment", caller.device);
    this.wake(`enroll:${s.id}`);
    return json({ session_id: s.id, client: await this.summary(s.initiator, "Phone") });
  }

  private async enrollStatus(id: string, url: URL, caller: Caller): Promise<Response> {
    const wait = Math.min(Number(url.searchParams.get("wait") ?? 0) || 0, 60);
    const deadline = Date.now() + wait * 1000;
    for (;;) {
      const s = await this.loadSession(id);
      if (!s) return json({ state: "expired", session_id: null, host: null });
      // Someone else's enrollment is indistinguishable from one that never
      // existed, so probing tells an attacker nothing.
      if (s.flow !== "enrollment" || s.initiator !== caller.device) throw ApiError.notFound("no such enrollment");
      if (s.peer) {
        return json({ state: "claimed", session_id: s.id, host: await this.summary(s.peer, "Computer") });
      }
      const left = deadline - Date.now();
      if (left <= 0) return json({ state: "waiting", session_id: null, host: null });
      await this.waitFor(`enroll:${id}`, left);
    }
  }

  private async enrollCancel(id: string, caller: Caller): Promise<Response> {
    const s = await this.loadSession(id);
    if (s) {
      if (s.initiator !== caller.device) throw ApiError.forbidden("not your enrollment");
      await this.dropSession(s);
    }
    this.wake(`enroll:${id}`);
    return new Response(null, { status: 204 });
  }

  // -------------------------------------------------------- six-digit codes

  private async pairStart(caller: Caller): Promise<Response> {
    await this.requireDevice(caller.device, "host", "pairing");
    const code = generatePairingCode();
    const s = await this.openSession("host_code", caller.device, code);
    return json({ session_id: s.id, code, expires_in_secs: CODE_TTL_MS / 1000 });
  }

  private async pairClaim(request: Request, caller: Caller): Promise<Response> {
    await this.requireDevice(caller.device, "client", "pairing");
    const body = await readJson(request);
    const code = parsePairingCode(String(body["code"] ?? ""));
    if (!code) throw ApiError.badRequest("codes are six digits");
    const s = await this.claimCode(code, "host_code", caller.device);
    return json({ session_id: s.id, host: await this.summary(s.initiator, "Computer") });
  }

  private async pairCancel(id: string, caller: Caller): Promise<Response> {
    const s = await this.loadSession(id);
    if (s) {
      if (s.initiator !== caller.device) throw ApiError.forbidden("not your pairing session");
      await this.dropSession(s);
    }
    return new Response(null, { status: 204 });
  }

  // ----------------------------------------------------------- the mailbox

  /** Which device may attach as `role`, given the flow. `null` = nobody yet. */
  private roleHolder(s: Session, role: "host" | "client"): string | null {
    const isInitiatorRole = s.flow === "host_code" ? role === "host" : role === "client";
    return isInitiatorRole ? s.initiator : s.peer;
  }

  private async mailboxSocket(id: string, url: URL, caller: Caller): Promise<Response> {
    const role = url.searchParams.get("role");
    if (role !== "host" && role !== "client") throw ApiError.badRequest("role must be host or client");
    const s = await this.loadSession(id);
    if (!s) throw ApiError.notFound("no such pairing session");
    if (this.roleHolder(s, role) !== caller.device) throw ApiError.forbidden("not a participant in this pairing");

    const pair = new WebSocketPair();
    const [client, server] = [pair[0], pair[1]];
    // Hibernatable: a pairing spends most of its life waiting for a human.
    this.ctx.acceptWebSocket(server, ["mailbox", `sess:${id}`, `mrole:${id}:${role}`]);
    const attachment: MailboxAttachment = { session: id, role, device: caller.device };
    server.serializeAttachment(attachment);

    // Anything the peer sent before this role attached. The two flows attach
    // in opposite orders — an enrolling client learns of the claim by polling
    // and can send its first PAKE frame while the host is still opening its
    // socket — and a mailbox that only forwards to whoever is currently
    // listening would drop it, leaving both sides waiting on each other.
    const key = `pend:${id}:${role}`;
    const held = (await this.ctx.storage.get<string[]>(key)) ?? [];
    if (held.length) {
      await this.ctx.storage.delete(key);
      for (const frame of held) server.send(base64ToBytes(frame));
    }
    return new Response(null, { status: 101, webSocket: client });
  }

  /** Relay one mailbox frame to the other role, watching only for the tag. */
  private async onMailboxMessage(_ws: WebSocket, att: MailboxAttachment, data: ArrayBuffer): Promise<void> {
    const other = att.role === "host" ? "client" : "host";
    // Forward first: the peer is waiting on this byte-for-byte, and none of
    // the bookkeeping below should sit in front of it.
    const peer = this.ctx.getWebSockets(`mrole:${att.session}:${other}`)[0];
    let delivered = false;
    if (peer) {
      try {
        peer.send(data);
        delivered = true;
      } catch {
        /* peer hung up mid-send */
      }
    }
    if (!delivered) {
      // Either the peer has not attached yet, or it finished and hung up. Hold
      // the frame: `dropSession` clears these, so a finished pairing leaves
      // nothing behind, and a peer yet to arrive still gets its mail.
      const key = `pend:${att.session}:${other}`;
      const queued = (await this.ctx.storage.get<string[]>(key)) ?? [];
      // Bounded, so a peer that never arrives cannot grow storage without end.
      if (queued.length < 32) {
        queued.push(bytesToBase64(new Uint8Array(data)));
        await this.ctx.storage.put(key, queued);
      }
    }

    let tag: string | null = null;
    try {
      tag = variantName(decodeCbor(new Uint8Array(data)));
    } catch {
      // Not something this service understands — and not its message to
      // understand. It has already been passed through unchanged.
    }
    if (tag !== "Done" && tag !== "Abort") return;

    const s = await this.loadSession(att.session);
    if (!s) return;
    if (tag === "Abort") {
      await this.dropSession(s);
      this.closeMailbox(att.session);
      return;
    }
    if (att.role === "host") s.host_done = true;
    else s.client_done = true;
    if (!(s.host_done && s.client_done)) {
      await this.ctx.storage.put(`sess:${s.id}`, s);
      return;
    }
    // Both sides say they finished: the pairing is real, and the session that
    // carried it has done its job.
    const client = this.roleHolder(s, "client");
    const host = this.roleHolder(s, "host");
    if (client && host) await this.addPairing(client, host);
    await this.dropSession(s);
    this.closeMailbox(att.session);
  }

  private closeMailbox(session: string): void {
    for (const ws of this.ctx.getWebSockets(`sess:${session}`)) {
      try {
        ws.close(1000, "pairing finished");
      } catch {
        /* already gone */
      }
    }
  }

  private async addPairing(client: string, host: string): Promise<void> {
    const key = `pair:${client}:${host}`;
    if (!(await this.ctx.storage.get(key))) {
      await this.ctx.storage.put(key, { client, host, created_at: Math.floor(Date.now() / 1000) });
    }
    this.wake("presence");
  }

  // ------------------------------------------------------------- presence

  private async presenceSocketUpgrade(request: Request, caller: Caller): Promise<Response> {
    const rec = await this.device(caller.device);
    if (!rec) throw ApiError.badRequest("register before connecting presence");
    // One presence socket per device: a reconnect replaces the old one rather
    // than leaving a ghost that `/v1/computers` would report as online.
    for (const old of this.ctx.getWebSockets(`pdev:${caller.device}`)) {
      try {
        old.close(1000, "replaced by a newer connection");
      } catch {
        /* already gone */
      }
    }
    const pair = new WebSocketPair();
    const [client, server] = [pair[0], pair[1]];
    this.ctx.acceptWebSocket(server, ["presence", `pdev:${caller.device}`]);
    const att: PresenceAttachment = {
      device: caller.device,
      name: rec.name,
      platform: rec.platform,
      caps: null,
      lastSeenAt: Date.now(),
    };
    server.serializeAttachment(att);
    this.wake("presence");
    return new Response(null, { status: 101, webSocket: client });
  }

  private async onPresenceMessage(ws: WebSocket, att: PresenceAttachment, text: string): Promise<void> {
    att.lastSeenAt = Date.now();
    let msg: Record<string, unknown>;
    try {
      msg = JSON.parse(text);
    } catch {
      ws.serializeAttachment(att);
      return;
    }
    switch (msg["t"]) {
      case "hello": {
        att.name = String(msg["name"] ?? att.name);
        att.platform = String(msg["platform"] ?? att.platform);
        att.caps = msg["caps"] ?? null;
        ws.serializeAttachment(att);
        // Keep the device record in step, so an offline host still lists with
        // the name it last announced.
        const rec = await this.device(att.device);
        if (rec) {
          rec.name = att.name;
          rec.platform = att.platform;
          rec.last_seen = Math.floor(Date.now() / 1000);
          await this.ctx.storage.put(`dev:${att.device}`, rec);
        }
        this.wake("presence");
        return;
      }
      case "ping":
        ws.serializeAttachment(att);
        // No reflexive address: this socket is TCP, so the port a host punches
        // from is not visible here. Claiming one would be worse than omitting
        // it — peers would punch at the wrong port and believe they had tried.
        ws.send(JSON.stringify({ t: "pong", reflexive: null }));
        return;
      case "answer": {
        ws.serializeAttachment(att);
        const id = String(msg["session_id"] ?? "");
        const sig = await this.ctx.storage.get<SignalSession>(`sig:${id}`);
        if (sig && sig.host === att.device) {
          sig.accepted = msg["accept"] === true;
          sig.host_candidates = msg["candidates"] ?? null;
          await this.ctx.storage.put(`sig:${id}`, sig);
          this.wake(`sig:${id}`);
        }
        return;
      }
      case "revoke": {
        ws.serializeAttachment(att);
        const other = String(msg["device_id"] ?? "");
        await this.ctx.storage.delete(`pair:${other}:${att.device}`);
        this.wake("presence");
        return;
      }
      default:
        ws.serializeAttachment(att);
    }
  }

  // --------------------------------------------------- hibernation handlers

  override async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const att = ws.deserializeAttachment() as PresenceAttachment | MailboxAttachment | null;
    if (!att) return;
    if ("role" in att) {
      if (typeof message !== "string") await this.onMailboxMessage(ws, att, message);
      return;
    }
    if (typeof message === "string") await this.onPresenceMessage(ws, att, message);
  }

  override async webSocketClose(ws: WebSocket): Promise<void> {
    const att = ws.deserializeAttachment() as PresenceAttachment | MailboxAttachment | null;
    if (att && !("role" in att)) {
      const rec = await this.device(att.device);
      if (rec) {
        rec.last_seen = Math.floor(Date.now() / 1000);
        await this.ctx.storage.put(`dev:${att.device}`, rec);
      }
      this.wake("presence");
    }
  }

  override async webSocketError(ws: WebSocket): Promise<void> {
    await this.webSocketClose(ws);
  }

  // ------------------------------------------------------------- computers

  private async listComputers(client: string): Promise<unknown[]> {
    const pairings = await this.ctx.storage.list<{ client: string; host: string }>({ prefix: `pair:${client}:` });
    const out: unknown[] = [];
    for (const [, p] of pairings) {
      const rec = await this.device(p.host);
      const live = this.presenceOf(p.host);
      // A host with a live socket but no record is one that unregistered
      // mid-session; a record with no socket is simply offline.
      if (!rec && !live) continue;
      out.push({
        device_id: p.host,
        name: live?.name ?? rec?.name ?? "Computer",
        platform: live?.platform ?? rec?.platform ?? "",
        online: !!live && Date.now() - live.lastSeenAt < PRESENCE_IDLE_MS,
        last_seen: rec?.last_seen ?? 0,
        caps: live?.caps ?? null,
      });
    }
    return out;
  }

  private async computers(url: URL, caller: Caller): Promise<Response> {
    const wait = Math.min(Number(url.searchParams.get("wait") ?? 0) || 0, 60);
    const deadline = Date.now() + wait * 1000;
    const first = JSON.stringify(await this.listComputers(caller.device));
    if (wait <= 0) return json({ computers: JSON.parse(first) });
    // Return early only on a real change: waking on every unrelated event
    // would turn the long poll into a busy loop on a shared object.
    for (;;) {
      const left = deadline - Date.now();
      if (left <= 0) break;
      await this.waitFor("presence", left);
      const next = JSON.stringify(await this.listComputers(caller.device));
      if (next !== first) return json({ computers: JSON.parse(next) });
    }
    return json({ computers: JSON.parse(first) });
  }

  // ------------------------------------------------------------- signaling

  private async sessionCreate(request: Request, caller: Caller): Promise<Response> {
    const body = await readJson(request);
    const host = String(body["host"] ?? "");
    if (!(await this.ctx.storage.get(`pair:${caller.device}:${host}`))) {
      throw ApiError.forbidden("not paired with that computer");
    }
    const live = this.presenceOf(host);
    if (!live) throw ApiError.conflict("that computer is offline");

    const id = randomHex(16);
    const sig: SignalSession = { id, client: caller.device, host, host_candidates: null, accepted: null, created: Date.now() };
    await this.ctx.storage.put(`sig:${id}`, sig);

    const delivered = this.sendPresence(host, {
      t: "offer",
      session_id: id,
      client: await this.summary(caller.device, "Phone"),
      candidates: body["candidates"] ?? { addrs: [] },
      // This deployment has no relay. Both fields absent together is how a
      // peer is told to go direct or not at all.
      relay: null,
      grant: null,
    });
    if (!delivered) {
      await this.ctx.storage.delete(`sig:${id}`);
      throw ApiError.conflict("that computer is offline");
    }
    return json({ session_id: id, relay: null, grant: null });
  }

  private async sessionGet(id: string, url: URL, caller: Caller): Promise<Response> {
    const wait = Math.min(Number(url.searchParams.get("wait") ?? 0) || 0, 30);
    const deadline = Date.now() + wait * 1000;
    for (;;) {
      const sig = await this.ctx.storage.get<SignalSession>(`sig:${id}`);
      if (!sig || (sig.client !== caller.device && sig.host !== caller.device)) {
        throw ApiError.notFound("no such session");
      }
      if (sig.accepted === true) return json({ state: "answered", host_candidates: sig.host_candidates });
      if (sig.accepted === false) return json({ state: "rejected", host_candidates: null });
      const left = deadline - Date.now();
      if (left <= 0) return json({ state: "pending", host_candidates: null });
      await this.waitFor(`sig:${id}`, left);
    }
  }
}

// ------------------------------------------------------------------ helpers

function expired(s: Session, now: number): boolean {
  if (s.peer !== null) return now - (s.claimed_at ?? s.created) > CLAIMED_TTL_MS;
  return now - s.created > (s.flow === "enrollment" ? ENROLL_TTL_MS : CODE_TTL_MS);
}

function bytesToBase64(b: Uint8Array): string {
  let s = "";
  for (const x of b) s += String.fromCharCode(x);
  return btoa(s);
}

function base64ToBytes(s: string): Uint8Array {
  const raw = atob(s);
  const out = new Uint8Array(raw.length);
  for (let i = 0; i < raw.length; i++) out[i] = raw.charCodeAt(i);
  return out;
}

function randomHex(bytes: number): string {
  return Array.from(crypto.getRandomValues(new Uint8Array(bytes)), (b) => b.toString(16).padStart(2, "0")).join("");
}

async function readJson(request: Request): Promise<Record<string, unknown>> {
  try {
    const v = await request.json();
    if (v && typeof v === "object" && !Array.isArray(v)) return v as Record<string, unknown>;
  } catch {
    /* fall through */
  }
  throw ApiError.badRequest("expected a JSON object");
}
