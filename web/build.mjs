#!/usr/bin/env node
// Builds the page into one file with nothing to load: `node web/build.mjs [path/to/kintsugi_wasm.wasm]`.
//
// The modules in src/ are put one after the other, each after what it imports. Each becomes a function that returns
// its exports, so that names stay apart; the entry stays open at the end, because it waits for the lab.
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { Script } from 'node:vm';
import { deflateRawSync } from 'node:zlib';

const web = dirname(fileURLToPath(import.meta.url)), src = join(web, 'src');
// `cargo` puts what it builds into CARGO_TARGET_DIR, if that is set.
const wasmPath = process.argv[2] ?? join(resolve(process.env.CARGO_TARGET_DIR || join(web, '../target')), 'wasm32-unknown-unknown/wasm/kintsugi_wasm.wasm');
if (!existsSync(wasmPath)) {
  console.error(`${wasmPath} is missing. This makes it: cargo build -p kintsugi-wasm --profile wasm --target wasm32-unknown-unknown`);
  process.exit(1);
}
const read = name => readFileSync(join(src, name), 'utf8');

function bundle(entry) {
  const done = new Set(), out = [], name = file => `$${file.replace('.js', '')}`;
  const visit = file => {
    if (done.has(file)) return;
    done.add(file);
    const exported = [];
    let body = read(file).trim();
    body = body.replace(/^import (\{[^}]*\}) from '\.\/([\w-]+\.js)';$/gm, (_, names, from) => {
      visit(from);
      return `const ${names} = ${name(from)};`;
    });
    body = body.replace(/^export (?=(?:async )?(?:function|const|class) ([\w$]+))/gm, (_, what) => (exported.push(what), ''));
    if (/^(import|export)\b/m.test(body)) throw new Error(`${file}: only plain named imports and exports can be put together`);
    if (file !== entry) body = `const ${name(file)} = (() => {\n${body}\nreturn { ${exported.join(', ')} };\n})();`;
    out.push(`// ---- src/${file} ----\n${body}\n`);
  };
  visit(entry);
  return out.join('\n');
}

const font = (family, file, weight) =>
  `@font-face { font-family: "${family}"; font-weight: ${weight}; font-display: block; src: url(data:font/woff2;base64,${readFileSync(join(src, 'fonts', file), 'base64')}) format("woff2"); }`;
const night = read('night.css').trimEnd();
const style = read('style.css')
  .replace('/*FONTS*/', () => [font('Hanken Grotesk', 'hanken-grotesk.woff2', '400 700'), font('Zen Old Mincho', 'zen-old-mincho.woff2', 600)].join('\n'))
  .replace('/*NIGHT*/', () => `@media (prefers-color-scheme: dark) { :root:not([data-theme=light]) {\n${night}\n} }\n:root[data-theme=dark] {\n${night}\n}`);

const script = bundle('main.js');
if (/<\/script|<!--/i.test(script)) throw new Error('the script would end its own tag');
// Finds syntax errors here and not in the browser.
new Script(`(async () => {${script}\n})`, { filename: 'kintsugi.js' });

const lab = readFileSync(wasmPath);
// Panic messages carry the paths of the sources, and with them the name of whoever built the lab.
const home = lab.toString('latin1').match(/[\\/](?:home|Users)[\\/][\w.-]+/);
if (home) console.warn(`note: the lab names a folder of this computer (${home[0]}). For a page that others get, build the lab with RUSTFLAGS="--remap-path-prefix=$HOME=~".`);
const packed = deflateRawSync(lab, { level: 9 }).toString('base64');
const wasm = `<script type="application/wasm-deflate-base64" id="lab-wasm">${packed}</script>`;
const page = read('index.html').replace('/*STYLE*/', () => style.trim()).replace('/*SCRIPT*/', () => script).replace('<!--WASM-->', () => wasm);
if (/(?:src|href)="(?!data:|#)|url\((?!data:)|@import/.test(page)) throw new Error('the page would load something');

const to = join(web, 'dist/kintsugi.html');
mkdirSync(dirname(to), { recursive: true });
writeFileSync(to, page);
console.log(`${relative(process.cwd(), to)}: ${Math.round(page.length / 1024)} KB, of it ${Math.round(wasm.length / 1024)} KB lab`);
