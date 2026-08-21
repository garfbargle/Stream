/**
 * The edge control plane end to end, in workerd, against the real Durable
 * Object — the same requests `stream-hostd` and the Android client make.
 *
 * What is *not* here is the PAKE itself: the mailbox is deliberately a dumb
 * relay that never parses the messages it carries, so proving it carries them
 * verbatim is proving its whole contract. The cryptographic pairing is covered
 * where it belongs, in `services/api/tests/api.rs` and the vertical slice,
 * against real Rust peers.
 */
import { SELF } from "cloudflare:test";
import { beforeEach, describe, expect, it } from "vitest";
import { api, Device, nextMessage, register, socket } from "./helpers";
import fixtures from "./fixtures.json";

const PAKE_A = Uint8Array.from(Buffer.from(fixtures.pair_msgs.pake_a, "hex"));
const DONE = Uint8Array.from(Buffer.from(fixtures.pair_msgs.done, "hex"));
const ABORT = Uint8Array.from(Buffer.from(fixtures.pair_msgs.abort, "hex"));
const PAKE_B = Uint8Array.from(Buffer.from(fixtures.pair_msgs.pake_b, "hex"));

let seed = 0;
const newDevice = () => Device.fromSeed((seed = (seed + 1) % 251) + 1);

describe("unauthenticated surface", () => {
  it("serves an installer pointing back at the host that served it", async () => {
    const res = await SELF.fetch("https://stream.test/i");
    expect(res.status).toBe(200);
    expect(res.headers.get("content-type")).toContain("shellscript");
    const body = await res.text();
    expect(body).toContain('BASE="${STREAM_INSTALL_BASE:-https://stream.test}"');
    expect(body).toContain("stream-hostd");
  });

  it("redirects known download targets and refuses invented ones", async () => {
    const ok = await SELF.fetch("https://stream.test/dl/linux-x86_64", { redirect: "manual" });
    expect(ok.status).toBe(302);
    expect(ok.headers.get("location")).toContain("stream-hostd-linux-x86_64");

    const sum = await SELF.fetch("https://stream.test/dl/macos-aarch64.sha256", { redirect: "manual" });
    expect(sum.headers.get("location")).toContain("stream-hostd-macos-aarch64.sha256");

    // Not a path-traversal vector and not a typo that silently 302s somewhere.
    for (const bad of ["/dl/linux-i686", "/dl/../secret", "/dl/"]) {
      expect((await SELF.fetch(`https://stream.test${bad}`, { redirect: "manual" })).status).toBe(404);
    }
  });

  it("refuses every /v1 request without a valid signature", async () => {
    const cases: Record<string, string>[] = [{}, { authorization: "garbage" }, { authorization: "Device notbase64!" }];
    for (const headers of cases) {
      const res = await SELF.fetch("https://stream.test/v1/computers", { headers });
      expect(res.status).toBe(401);
      expect((await res.json<any>()).error).toBe("unauthorized");
    }
  });

  it("will not let a client assert its own device id", async () => {
    // The Worker rebuilds the headers it sends the Hub, so a forged one cannot
    // ride along with an otherwise valid request.
    const victim = newDevice();
    const attacker = newDevice();
    await register(victim, "Victim", "client");
    const res = await SELF.fetch("https://stream.test/v1/devices/me", {
      headers: { authorization: attacker.header(), "x-stream-device": victim.deviceId },
    });
    expect(res.status).toBe(404);
  });
});

describe("devices", () => {
  it("registers idempotently and keeps the first registration time", async () => {
    const d = newDevice();
    const first = await api(d, "POST", "/v1/devices/register", { name: "Fold", platform: "android", kind: "client", version: "1" });
    expect(first.status).toBe(200);
    expect(first.body.device_id).toBe(d.deviceId);

    const me = await api(d, "GET", "/v1/devices/me");
    const registeredAt = me.body.registered_at;

    await api(d, "POST", "/v1/devices/register", { name: "Fold 2", platform: "android", kind: "client", version: "2" });
    const after = await api(d, "GET", "/v1/devices/me");
    expect(after.body.name).toBe("Fold 2");
    expect(after.body.registered_at).toBe(registeredAt);
  });

  it("rejects a replayed authentication token", async () => {
    const d = newDevice();
    await register(d, "Fold", "client");
    const header = d.header();
    const once = await SELF.fetch("https://stream.test/v1/devices/me", { headers: { authorization: header } });
    expect(once.status).toBe(200);
    const twice = await SELF.fetch("https://stream.test/v1/devices/me", { headers: { authorization: header } });
    expect(twice.status).toBe(401);
  });
});

describe("enrollment", () => {
  let phone: Device;
  let computer: Device;

  beforeEach(async () => {
    phone = newDevice();
    computer = newDevice();
    await register(phone, "Fold", "client");
    await register(computer, "Studio", "host");
  });

  it("hands out a command carrying the code, and follows it to paired", async () => {
    const start = await api(phone, "POST", "/v1/enroll/start", {});
    expect(start.status).toBe(200);
    const { code, enroll_id, install, expires_in_secs } = start.body;
    expect(code).toHaveLength(10);
    expect(install.unix).toBe(`curl -fsSL https://stream.test/i | sh -s -- ${code}`);
    expect(install.windows).toBeNull();
    expect(expires_in_secs).toBe(1800);

    expect((await api(phone, "GET", `/v1/enroll/${enroll_id}`)).body.state).toBe("waiting");

    const claim = await api(computer, "POST", "/v1/enroll/claim", { code });
    expect(claim.status).toBe(200);
    expect(claim.body.client.name).toBe("Fold");
    expect(claim.body.session_id).toBe(enroll_id);

    const status = await api(phone, "GET", `/v1/enroll/${enroll_id}`);
    expect(status.body.state).toBe("claimed");
    expect(status.body.host.name).toBe("Studio");
  });

  it("accepts the code in the shape a human might retype it", async () => {
    const { code, enroll_id } = (await api(phone, "POST", "/v1/enroll/start", {})).body;
    const grouped = `${code.slice(0, 4)}-${code.slice(4, 8)}-${code.slice(8)}`.toLowerCase();
    const claim = await api(computer, "POST", "/v1/enroll/claim", { code: grouped });
    expect(claim.status).toBe(200);
    expect(claim.body.session_id).toBe(enroll_id);
  });

  it("spends the code on first use", async () => {
    const { code } = (await api(phone, "POST", "/v1/enroll/start", {})).body;
    expect((await api(computer, "POST", "/v1/enroll/claim", { code })).status).toBe(200);

    const other = newDevice();
    await register(other, "Impostor", "host");
    expect((await api(other, "POST", "/v1/enroll/claim", { code })).status).toBe(404);
  });

  it("voids the previous command when a new one is issued", async () => {
    const first = (await api(phone, "POST", "/v1/enroll/start", {})).body.code;
    const second = (await api(phone, "POST", "/v1/enroll/start", {})).body.code;
    expect(first).not.toBe(second);
    expect((await api(computer, "POST", "/v1/enroll/claim", { code: first })).status).toBe(404);
    expect((await api(computer, "POST", "/v1/enroll/claim", { code: second })).status).toBe(200);
  });

  it("keeps an enrollment private to the client that opened it", async () => {
    const { code, enroll_id } = (await api(phone, "POST", "/v1/enroll/start", {})).body;
    const nosy = newDevice();
    await register(nosy, "Nosy", "client");

    expect((await api(nosy, "GET", `/v1/enroll/${enroll_id}`)).status).toBe(404);
    // A client cannot claim an enrollment even knowing the exact secret.
    expect((await api(nosy, "POST", "/v1/enroll/claim", { code })).status).toBe(403);
    // And it still works for a real host.
    expect((await api(computer, "POST", "/v1/enroll/claim", { code })).status).toBe(200);
  });

  it("will not let the six-digit route consume an enrollment code", async () => {
    const { code } = (await api(phone, "POST", "/v1/enroll/start", {})).body;
    expect((await api(phone, "POST", "/v1/pair/claim", { code })).status).toBe(400);
    expect((await api(computer, "POST", "/v1/enroll/claim", { code })).status).toBe(200);
  });

  it("cancels, and the command stops working", async () => {
    const { code, enroll_id } = (await api(phone, "POST", "/v1/enroll/start", {})).body;
    expect((await api(phone, "DELETE", `/v1/enroll/${enroll_id}`)).status).toBe(204);
    expect((await api(computer, "POST", "/v1/enroll/claim", { code })).status).toBe(404);
    expect((await api(phone, "GET", `/v1/enroll/${enroll_id}`)).body.state).toBe("expired");
  });

  it("wakes a long poll on the claim rather than the deadline", async () => {
    const { code, enroll_id } = (await api(phone, "POST", "/v1/enroll/start", {})).body;
    const began = Date.now();
    const waiting = api(phone, "GET", `/v1/enroll/${enroll_id}?wait=30`);
    await api(computer, "POST", "/v1/enroll/claim", { code });
    const status = await waiting;
    expect(status.body.state).toBe("claimed");
    expect(Date.now() - began).toBeLessThan(10_000);
  });
});

describe("the pairing mailbox", () => {
  let phone: Device;
  let computer: Device;
  let enrollId: string;

  beforeEach(async () => {
    phone = newDevice();
    computer = newDevice();
    await register(phone, "Fold", "client");
    await register(computer, "Studio", "host");
    const { code, enroll_id } = (await api(phone, "POST", "/v1/enroll/start", {})).body;
    enrollId = enroll_id;
    await api(computer, "POST", "/v1/enroll/claim", { code });
  });

  it("relays frames between the two roles byte for byte", async () => {
    const hostWs = await socket(computer, `/v1/pair/${enrollId}/ws?role=host`);
    const clientWs = await socket(phone, `/v1/pair/${enrollId}/ws?role=client`);

    const arrived = nextMessage(hostWs);
    clientWs.send(PAKE_A);
    const got = new Uint8Array((await arrived) as ArrayBuffer);
    expect(Array.from(got)).toEqual(Array.from(PAKE_A));
  });

  it("holds a frame sent before the other role attaches", async () => {
    // The enrollment flow attaches in the opposite order to the six-digit one:
    // the client learns of the claim by polling and can speak while the host
    // is still opening its socket. Forwarding only to whoever is currently
    // listening would drop that frame and hang both sides.
    const clientWs = await socket(phone, `/v1/pair/${enrollId}/ws?role=client`);
    clientWs.send(PAKE_A);
    await new Promise((r) => setTimeout(r, 100));

    const hostWs = await socket(computer, `/v1/pair/${enrollId}/ws?role=host`);
    const got = new Uint8Array((await nextMessage(hostWs)) as ArrayBuffer);
    expect(Array.from(got)).toEqual(Array.from(PAKE_A));
  });

  it("keeps held frames in order", async () => {
    const clientWs = await socket(phone, `/v1/pair/${enrollId}/ws?role=client`);
    clientWs.send(PAKE_A);
    clientWs.send(PAKE_B);
    await new Promise((r) => setTimeout(r, 100));

    const hostWs = await socket(computer, `/v1/pair/${enrollId}/ws?role=host`);
    const first = new Uint8Array((await nextMessage(hostWs)) as ArrayBuffer);
    const second = new Uint8Array((await nextMessage(hostWs)) as ArrayBuffer);
    expect(Array.from(first)).toEqual(Array.from(PAKE_A));
    expect(Array.from(second)).toEqual(Array.from(PAKE_B));
  });

  it("records the pairing only when both sides report Done", async () => {
    const hostWs = await socket(computer, `/v1/pair/${enrollId}/ws?role=host`);
    const clientWs = await socket(phone, `/v1/pair/${enrollId}/ws?role=client`);

    hostWs.send(DONE);
    await nextMessage(clientWs);
    // One Done is not a pairing.
    expect((await api(phone, "GET", "/v1/computers")).body.computers).toHaveLength(0);

    clientWs.send(DONE);
    await new Promise((r) => setTimeout(r, 100));
    const list = (await api(phone, "GET", "/v1/computers")).body.computers;
    expect(list).toHaveLength(1);
    expect(list[0].name).toBe("Studio");
    expect(list[0].online).toBe(false);
  });

  it("records the pairing even when the first side hangs up immediately", async () => {
    // What the Rust host actually does: it sends its identity and Done in one
    // go and drops the connection. Anything remembered on that socket is gone
    // before the other side answers.
    const hostWs = await socket(computer, `/v1/pair/${enrollId}/ws?role=host`);
    const clientWs = await socket(phone, `/v1/pair/${enrollId}/ws?role=client`);
    hostWs.send(DONE);
    hostWs.close();
    await new Promise((r) => setTimeout(r, 100));

    clientWs.send(DONE);
    await new Promise((r) => setTimeout(r, 100));
    const list = (await api(phone, "GET", "/v1/computers")).body.computers;
    expect(list).toHaveLength(1);
    expect(list[0].name).toBe("Studio");
  });

  it("records nothing when a side aborts", async () => {
    const hostWs = await socket(computer, `/v1/pair/${enrollId}/ws?role=host`);
    const clientWs = await socket(phone, `/v1/pair/${enrollId}/ws?role=client`);
    clientWs.send(ABORT);
    await nextMessage(hostWs);
    await new Promise((r) => setTimeout(r, 100));
    expect((await api(phone, "GET", "/v1/computers")).body.computers).toHaveLength(0);
  });

  it("admits only the session's own two devices, each in its own role", async () => {
    const outsider = newDevice();
    await register(outsider, "Elsewhere", "host");

    await expect(socket(outsider, `/v1/pair/${enrollId}/ws?role=host`)).rejects.toThrow();
    // Right devices, swapped roles.
    await expect(socket(phone, `/v1/pair/${enrollId}/ws?role=host`)).rejects.toThrow();
    await expect(socket(computer, `/v1/pair/${enrollId}/ws?role=client`)).rejects.toThrow();
    await expect(socket(computer, `/v1/pair/${enrollId}/ws?role=nonsense`)).rejects.toThrow();
  });

  it("refuses a host role on an enrollment nobody has claimed", async () => {
    const fresh = newDevice();
    await register(fresh, "Fresh", "client");
    const { enroll_id } = (await api(fresh, "POST", "/v1/enroll/start", {})).body;
    await expect(socket(computer, `/v1/pair/${enroll_id}/ws?role=host`)).rejects.toThrow();
  });
});

describe("presence and signaling", () => {
  let phone: Device;
  let computer: Device;

  /** Pair the two through the mailbox, as the real flow does. */
  async function pair(): Promise<void> {
    const { code, enroll_id } = (await api(phone, "POST", "/v1/enroll/start", {})).body;
    await api(computer, "POST", "/v1/enroll/claim", { code });
    const hostWs = await socket(computer, `/v1/pair/${enroll_id}/ws?role=host`);
    const clientWs = await socket(phone, `/v1/pair/${enroll_id}/ws?role=client`);
    hostWs.send(DONE);
    clientWs.send(DONE);
    await new Promise((r) => setTimeout(r, 100));
  }

  beforeEach(async () => {
    phone = newDevice();
    computer = newDevice();
    await register(phone, "Fold", "client");
    await register(computer, "Studio", "host");
    await pair();
  });

  it("reports a computer online while it holds a presence socket", async () => {
    const before = (await api(phone, "GET", "/v1/computers")).body.computers;
    expect(before[0].online).toBe(false);

    const presence = await socket(computer, "/v1/presence/ws");
    presence.send(JSON.stringify({ t: "hello", name: "Studio Mac", platform: "macos", caps: { audio: false }, candidates: { addrs: [] } }));
    await new Promise((r) => setTimeout(r, 100));

    const after = (await api(phone, "GET", "/v1/computers")).body.computers;
    expect(after[0].online).toBe(true);
    expect(after[0].name).toBe("Studio Mac");
    expect(after[0].caps).toEqual({ audio: false });
  });

  it("answers a ping without inventing a reflexive address", async () => {
    const presence = await socket(computer, "/v1/presence/ws");
    presence.send(JSON.stringify({ t: "ping" }));
    const pong = JSON.parse((await nextMessage(presence)) as string);
    expect(pong.t).toBe("pong");
    // This socket is TCP: the UDP port a host would punch from is not visible
    // here, and a made-up one is worse than none.
    expect(pong.reflexive).toBeNull();
  });

  it("carries an offer to the host and the answer back", async () => {
    const presence = await socket(computer, "/v1/presence/ws");
    presence.send(JSON.stringify({ t: "hello", name: "Studio", platform: "macos", caps: null, candidates: { addrs: [] } }));
    await new Promise((r) => setTimeout(r, 50));

    const offered = nextMessage(presence);
    const created = await api(phone, "POST", "/v1/sessions", {
      host: computer.deviceId,
      candidates: { addrs: ["192.168.1.5:41234"] },
    });
    expect(created.status).toBe(200);
    // No relay in this deployment, and it says so rather than inventing one.
    expect(created.body.relay).toBeNull();
    expect(created.body.grant).toBeNull();

    const offer = JSON.parse((await offered) as string);
    expect(offer.t).toBe("offer");
    expect(offer.session_id).toBe(created.body.session_id);
    expect(offer.client.name).toBe("Fold");
    expect(offer.candidates.addrs).toEqual(["192.168.1.5:41234"]);
    expect(offer.relay).toBeNull();

    const pending = await api(phone, "GET", `/v1/sessions/${offer.session_id}`);
    expect(pending.body.state).toBe("pending");

    const waiting = api(phone, "GET", `/v1/sessions/${offer.session_id}?wait=20`);
    presence.send(JSON.stringify({ t: "answer", session_id: offer.session_id, accept: true, candidates: { addrs: ["203.0.113.9:5000"] } }));
    const answered = await waiting;
    expect(answered.body.state).toBe("answered");
    expect(answered.body.host_candidates.addrs).toEqual(["203.0.113.9:5000"]);
  });

  it("refuses a session to an unpaired or offline computer", async () => {
    const stranger = newDevice();
    await register(stranger, "Stranger", "host");
    const forbidden = await api(phone, "POST", "/v1/sessions", { host: stranger.deviceId, candidates: { addrs: [] } });
    expect(forbidden.status).toBe(403);

    // Paired, but with no presence socket open.
    const offline = await api(phone, "POST", "/v1/sessions", { host: computer.deviceId, candidates: { addrs: [] } });
    expect(offline.status).toBe(409);
  });

  it("lets a host revoke a pairing from its presence socket", async () => {
    const presence = await socket(computer, "/v1/presence/ws");
    presence.send(JSON.stringify({ t: "revoke", device_id: phone.deviceId }));
    await new Promise((r) => setTimeout(r, 100));
    expect((await api(phone, "GET", "/v1/computers")).body.computers).toHaveLength(0);
  });

  it("replaces a stale presence socket rather than leaving a ghost online", async () => {
    const first = await socket(computer, "/v1/presence/ws");
    first.send(JSON.stringify({ t: "hello", name: "Studio", platform: "macos", caps: null, candidates: { addrs: [] } }));
    await new Promise((r) => setTimeout(r, 50));

    const second = await socket(computer, "/v1/presence/ws");
    second.send(JSON.stringify({ t: "hello", name: "Studio", platform: "macos", caps: null, candidates: { addrs: [] } }));
    await new Promise((r) => setTimeout(r, 100));

    // Exactly one computer, still online, reached through the newer socket.
    const list = (await api(phone, "GET", "/v1/computers")).body.computers;
    expect(list).toHaveLength(1);
    expect(list[0].online).toBe(true);

    const offered = nextMessage(second);
    await api(phone, "POST", "/v1/sessions", { host: computer.deviceId, candidates: { addrs: [] } });
    expect(JSON.parse((await offered) as string).t).toBe("offer");
  });

  it("has no relay to describe", async () => {
    expect((await api(phone, "GET", "/v1/relay/info")).status).toBe(404);
  });
});
