// Local, private record of why a Pi extension provider turn failed.
//
// The host never shows a provider's own error text (it can carry request
// details), so a failed turn names only the provider and stage. This keeps the
// text on this machine, in the adapter's owner-only cache directory, redacted,
// one bounded line per failure, so the cause can be read after the fact.
// Best effort by contract: logging can never fail or slow a turn.
import { appendFileSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { startupCacheDirectory } from './startup-cache.mjs';

export const providerErrorLogName = 'provider-errors.log';
const limitBytes = 128 * 1024, keepBytes = 64 * 1024, messageChars = 600;
// Each rule keeps its first capture group (a scheme word, key name or URL user)
// and replaces the credential after it. Rules run in order; a whole cookie
// header goes first so no later rule leaves a cookie value behind.
const redactions = [
  // Every cookie in a Cookie or Set-Cookie header, up to a quote, brace or end.
  /(\b(?:set-)?cookie["']?\s*[:=]\s*["']?)[^"'}]+/gi,
  // The password in a URL's user information: //user:password@host.
  /(\/\/[^\s/:@]+:)[^\s/@]+(?=@)/g,
  // A credential in a query string, such as Gemini's ?key=.
  /([?&](?:key|api[_-]?key|access_token|token|auth|sig|signature|password)=)[^&\s"'#]+/gi,
  // An HTTP scheme word stays and the credential after it goes; a bare `token`
  // counts only before something token-shaped, so "token budget" stays.
  /(\b(?:bearer|basic)\s+)[^\s"',;]+/gi,
  /(\btoken\s+)[A-Za-z0-9._~+/=-]{16,}/gi,
  // Vendor key formats recognizable without a key name.
  /()\b(?:sk|pk|key|tok|ghp|gho|ghu|ghs|ghr|github_pat|glpat|xox[abprs])[-_][A-Za-z0-9_-]{10,}/gi,
  /()\b(?:AIza[0-9A-Za-z_-]{30,}|(?:AKIA|ASIA)[0-9A-Z]{16})\b/g,
  /()\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+/g,
  // A credential-named key, whose value may start with a scheme word.
  /((?:api[_-]?key|token|authorization|password|secret)["']?\s*[:=]\s*["']?(?:(?:bearer|basic)\s+)?)[^\s"',;}]+/gi,
];

export function redactProviderError(value) {
  let text = (typeof value === 'string' ? value : '').replace(/[\u0000-\u001f\u007f]+/g, ' ');
  for (const rule of redactions) text = text.replace(rule, (_, kept) => `${kept ?? ''}[redacted]`);
  return text.replace(/\s+/g, ' ').trim().slice(0, messageChars);
}

// Returns the log path when a line was written, so the caller can point to it.
export function recordProviderError(provider, message) {
  try {
    const directory = startupCacheDirectory();
    const text = redactProviderError(message);
    if (!directory || !text) return undefined;
    const path = join(directory, providerErrorLogName);
    appendFileSync(path, `${new Date().toISOString()} ${redactProviderError(String(provider)).slice(0, 80)} ${text}\n`, { mode: 0o600 });
    if (statSync(path).size > limitBytes) {
      // Keep the newest lines, starting on a line boundary.
      const tail = readFileSync(path).subarray(-keepBytes).toString('utf8');
      writeFileSync(path, tail.slice(tail.indexOf('\n') + 1), { mode: 0o600 });
    }
    return path;
  } catch {
    // Diagnostics only.
    return undefined;
  }
}
