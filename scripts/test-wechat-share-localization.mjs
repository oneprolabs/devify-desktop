import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const native = new URL('../src-tauri/macos/wechat-share/', import.meta.url);
const receiver = fs.readFileSync(new URL('Receiver.m', native), 'utf8');
const keys = new Set([...receiver.matchAll(/ShareText\(@"([\w.]+)"\)/g)].map(match => match[1]));
assert.ok(keys.size >= 13, 'Every extension-visible message must be localized');
assert.doesNotMatch(receiver, /@"[^"\n]*\p{Script=Han}/u, 'No hard-coded Chinese user-visible literals in the extension');
function strings(locale) {
  const text = fs.readFileSync(new URL(`${locale}.lproj/Localizable.strings`, native), 'utf8');
  const entries = [...text.matchAll(/^"([\w.]+)"\s*=\s*("(?:[^"\\]|\\.)*");$/gm)];
  const values = Object.fromEntries(entries.map(([, key, value]) => [key, JSON.parse(value)]));
  assert.equal(entries.length, Object.keys(values).length, `${locale} has duplicate keys`);
  assert.deepEqual(new Set(Object.keys(values)), keys, `${locale} resources match the source keys`);
  return Object.values(values);
}
assert.ok(strings('en').every(value => value && !/\p{Script=Han}/u.test(value)), 'Every English prompt is English');
assert.ok(strings('zh-Hans').every(value => /\p{Script=Han}/u.test(value)), 'Chinese prompts remain localized');
const build = fs.readFileSync(new URL('build-wechat-share-extension.sh', import.meta.url), 'utf8');
assert.match(build, /CFBundleDevelopmentRegion.*en/);
assert.match(build, /for locale in en zh-Hans/);
assert.match(build, /\$locale\.lproj\/Localizable.strings/);
// Exercise the exact Foundation lookup in both isolated bundle identities on macOS.
if (process.platform === 'darwin') {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'aimychats-share-localization-'));
  try {
    const executable = path.join(root, 'localization-tests');
    const compile = spawnSync('clang', ['-fobjc-arc', '-framework', 'Foundation',
      fileURLToPath(new URL('ShareLocalizationTests.m', native)), '-o', executable], { stdio: 'pipe' });
    assert.equal(compile.status, 0, compile.stderr?.toString());
    for (const id of ['local.wechat.devifybridge.dev.wechat-share', 'local.wechat.devifybridge.wechat-share']) {
      const bundle = path.join(root, id + '.appex');
      const contents = path.join(bundle, 'Contents');
      for (const locale of ['en', 'zh-Hans']) {
        const resource = path.join(contents, 'Resources', `${locale}.lproj`);
        fs.mkdirSync(resource, { recursive: true });
        fs.copyFileSync(new URL(`${locale}.lproj/Localizable.strings`, native), path.join(resource, 'Localizable.strings'));
      }
      fs.writeFileSync(path.join(contents, 'Info.plist'), `<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>${id}</string>
<key>CFBundleDevelopmentRegion</key><string>en</string><key>CFBundlePackageType</key><string>XPC!</string></dict></plist>`);
      const result = spawnSync(executable, [bundle], { stdio: 'pipe' });
      assert.equal(result.status, 0, result.stderr?.toString());
      console.log(result.stdout.toString().trim());
    }
  } finally { fs.rmSync(root, { recursive: true, force: true }); }
}
console.log('WeChat share extension: complete English and Chinese resources, English fallback and packaging checked.');
