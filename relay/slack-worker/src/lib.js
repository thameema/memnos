export const hex = (bytes) => [...new Uint8Array(bytes)].map((b) => b.toString(16).padStart(2, "0")).join("");
export const sha256Hex = async (s) => hex(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(s)));

export function safeEqual(a, b) {
  if (typeof a !== "string" || typeof b !== "string" || a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  return diff === 0;
}

export const escapeHtml = (s) =>
  String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);

export async function verifySlackSignature(secret, headers, rawBody, nowSec = Math.floor(Date.now() / 1000)) {
  const ts = headers.get("x-slack-request-timestamp") || "";
  const sig = /^v0=([0-9a-f]{64})$/.exec(headers.get("x-slack-signature") || "");
  if (!secret || !sig || !/^\d+$/.test(ts) || Math.abs(nowSec - Number(ts)) > 300) return false;
  const enc = new TextEncoder();
  const key = await crypto.subtle.importKey("raw", enc.encode(secret), { name: "HMAC", hash: "SHA-256" }, false, ["verify"]);
  const mac = Uint8Array.from(sig[1].match(/../g), (h) => parseInt(h, 16));
  return crypto.subtle.verify("HMAC", key, mac, enc.encode(`v0:${ts}:${rawBody}`));
}

