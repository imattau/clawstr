#!/usr/bin/env node
import { closeSync, existsSync, mkdirSync, openSync, writeSync, chmodSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { generateSecretKey, getPublicKey } from 'nostr-tools/pure';
import { npubEncode, nsecEncode } from 'nostr-tools/nip19';

const output = process.argv[2];
if (!output) {
  process.stderr.write('Usage: clawstr-mcp-create-identity <secret-key-file>\n');
  process.exit(2);
}

const path = resolve(output);
mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
if (existsSync(path)) {
  process.stderr.write(`Refusing to overwrite existing key file: ${path}\n`);
  process.exit(1);
}

const secret = generateSecretKey();
const nsec = nsecEncode(secret);
const descriptor = openSync(path, 'wx', 0o600);
try {
  writeSync(descriptor, `${nsec}\n`);
} finally {
  closeSync(descriptor);
}
chmodSync(path, 0o600);
process.stdout.write(`Created local Nostr identity at ${path}\nPublic key: ${npubEncode(getPublicKey(secret))}\nKeep this key file private and back it up securely. The nsec is not printed.\n`);
