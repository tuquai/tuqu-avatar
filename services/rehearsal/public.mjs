// The public entrance (自助公网直播): a second listener on 127.0.0.1 that only Cloudflare Tunnel's
// cloudflared reaches. It serves the viewer page and nothing else, so the owner page, the push key
// and the health check never reach the internet whatever the tunnel routes.

export const PUBLIC_PORT = 18256;

/** The file or call under the viewer path, or null for anything the public may not reach. */
export function viewerName(pathname, viewer) {
  return pathname.startsWith(viewer) ? pathname.slice(viewer.length) : null;
}

/**
 * Where a link that lost its trailing slash belongs: chat apps and hand copying often drop it, and
 * without it the page's relative addresses miss the room. Null when it is not such a link.
 */
export function withSlash(pathname, prefixes) {
  return prefixes.find(p => pathname + '/' === p) ?? null;
}

/**
 * Whom a viewer is counted as for the rate limit. Behind the tunnel every request comes from
 * cloudflared on this machine; Cloudflare puts the viewer's address in CF-Connecting-IP. Only the
 * public entrance trusts it: on the LAN anyone could write that header.
 */
export function clientKey(req, isPublic) {
  const ip = isPublic ? req.headers['cf-connecting-ip'] : null;
  return typeof ip === 'string' && ip.length > 0 && ip.length <= 64 ? ip : req.socket.remoteAddress;
}

/** A post must come from the room's own page: the public domain over HTTPS, or the LAN address. */
export function sameOrigin(req, isPublic, lanOrigin) {
  if (!isPublic) return req.headers.origin === lanOrigin;
  const host = req.headers.host;
  return typeof host === 'string' && /^[a-z0-9.-]+$/i.test(host) && req.headers.origin === 'https://' + host;
}
