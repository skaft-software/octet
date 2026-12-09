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
// An HTTP scheme word (`Bearer`, `Basic`) stays and the credential after it goes,
// including after a credential-named key, whose value may start with a scheme.
const secrets = /(\b(?:bearer|basic)\s+)[^\s"',;]+|\b(?:sk|pk|key|tok|ghp|gho)[-_][A-Za-z0-9_-]{12,}|((?:api[_-]?key|token|authorization|password|secret|cookie)["']?\s*[:=]\s*["']?(?:(?:bearer|basic)\s+)?)[^\s"',;}]+/gi;

export function redactProviderError(value) {
  const text = typeof value === 'string' ? value : '';
  return text.replace(/[\u0000-\u001f\u007f]+/g, ' ').replace(secrets, (_, bearer, assigned) => `${bearer ?? assigned ?? ''}[redacted]`)
    .replace(/\s+/g, ' ').trim().slice(0, messageChars);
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
