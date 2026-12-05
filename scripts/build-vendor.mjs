#!/usr/bin/env node
// Copies the release CLI into vendor/<platform>-<arch>/ for npm packaging.
import { chmodSync, copyFileSync, mkdirSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const platform = `${process.platform}-${process.arch}`;
const name = process.platform === 'win32' ? 'toolhome.exe' : 'toolhome';
const source = join(root, 'rust', 'target', 'release', name);
const targetDir = join(root, 'vendor', platform);
mkdirSync(targetDir, { recursive: true });
copyFileSync(source, join(targetDir, name));
if (process.platform !== 'win32') chmodSync(join(targetDir, name), 0o755);
console.log(`vendored ${source} -> ${join(targetDir, name)}`);
