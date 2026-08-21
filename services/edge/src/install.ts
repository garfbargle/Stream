/**
 * The two things a computer being set up needs from this service before it
 * has any identity at all: the installer, and the binary.
 *
 * Both are unauthenticated by necessity — the machine running them has not
 * been registered yet — so neither reveals anything. The installer is the same
 * bytes for everybody (the setup code is a command-line argument, not part of
 * the script), and downloads are a redirect to a public release.
 */

import installer from "../../../scripts/install.sh";

/** Targets `stream-hostd` is published for; see .github/workflows/hostd.yml. */
const TARGETS = new Set(["linux-x86_64", "linux-aarch64", "macos-x86_64", "macos-aarch64"]);

export function installScript(origin: string): Response {
  // The script defaults to the production origin; point it back at whatever
  // host actually served it, so a workers.dev preview installs a host that
  // talks to that preview rather than to production.
  const body = installer.replace(
    "BASE=\"${STREAM_INSTALL_BASE:-https://stream.c0di.com}\"",
    `BASE="\${STREAM_INSTALL_BASE:-${origin}}"`,
  );
  return new Response(body, {
    headers: {
      "content-type": "text/x-shellscript; charset=utf-8",
      // A stale installer would hand out a code to the wrong service.
      "cache-control": "no-store",
    },
  });
}

/** `/dl/<target>` and `/dl/<target>.sha256` → the published release asset. */
export function download(path: string, releaseBase: string): Response | null {
  const name = path.slice("/dl/".length);
  const target = name.endsWith(".sha256") ? name.slice(0, -".sha256".length) : name;
  if (!TARGETS.has(target)) return null;
  return Response.redirect(`${releaseBase}/stream-hostd-${name}`, 302);
}
