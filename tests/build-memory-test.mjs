// Compile the production mount/unmount markup with small test data, without Tauri
// or a user's profile. The browser test checks DOM retention, not a promised RSS drop.
import { readFileSync, mkdirSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { build } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

const root = fileURLToPath(new URL('../', import.meta.url));
const reader = readFileSync(`${root}/src/lib/Reader.svelte`, 'utf8');
const app = readFileSync(`${root}/src/App.svelte`, 'utf8');
const galleryScript = reader.slice(reader.indexOf('  let galleryDialog ='), reader.indexOf('  let lastGalleryWheel ='));
const openGallery = reader.slice(reader.indexOf('  async function openGalleryImage('), reader.indexOf('  function confirmJumpTo('));
const start = reader.indexOf('  <dialog class="modal" bind:this={galleryDialog}');
const end = reader.indexOf('</dialog>', start) + '</dialog>'.length;
const galleryMarkup = reader.slice(start, end).replace(/<(?!ZoomableImage)[A-Z]\w*\b[^>]*\/>/g, '<svg></svg>');
const dictStart = app.indexOf('      <div class="absolute inset-0 {view ===');
const dictionaryMarkup = app.slice(dictStart, app.indexOf('</div>', dictStart) + '</div>'.length);
const dictionaryEffect = app.match(/  \$effect\(\(\) => \{\n    if \(view === "dictionary"\) dictionaryVisited = true;\n  \}\);/)[0];
const component = `<script lang="ts">
import {tick} from 'svelte';
import ZoomableImage from '${root}/src/lib/ZoomableImage.svelte';
import DictionarySearch from 'virtual:dictionary.svelte';
const bookInfo = {images: Array.from({length:20}, (_,i) => i+'.svg')};
const id = 'test';
const macChrome = false;
function schemeUrl(_scheme: string, path: string) { return '/image.svg#'+path; }
function closePopups() {}
async function invoke(..._args: any[]): Promise<any> {}
async function save(..._args: any[]) { return null; }
async function message(..._args: any[]) {}
let view = $state('books');
let dictionaryVisited = $state(false);
${dictionaryEffect}
${galleryScript}
${openGallery.replace('async function openGalleryImage', 'export async function openGalleryImage')}
export function closeGallery() { galleryDialog?.close(); }
export function moveGallery(i: number) { galleryGoTo(i); }
export function setView(next: string) { view = next; }
</script>
${dictionaryMarkup}
${galleryMarkup}
<style>
.carousel { display:flex; width:600px; height:400px; overflow:auto; }
.carousel-item { flex:0 0 100%; width:600px; height:400px; }
.invisible { visibility:hidden; }
</style>`;

const testCode = `import {mount, tick} from 'svelte';
import Fixture from 'virtual:fixture.svelte';
const fixture = mount(Fixture, {target: document.body});
const pause = () => new Promise(resolve => setTimeout(resolve, 50));
const check = (ok, name) => {if (!ok) throw new Error(name)};
const frames = () => [...document.querySelectorAll('iframe')];
const full = () => [...document.querySelectorAll('.carousel img')];
const passed = [];
try {
 await tick();
 check(frames().length === 0, 'no hidden dictionary iframe before first use');
 check(document.querySelectorAll('dialog img').length === 0, 'no gallery images while closed');
 await fixture.openGalleryImage(); await pause();
 check(full().length === 2, 'active image + one neighbor at first image');
 fixture.moveGallery(7); await tick(); await pause();
 check(full().length === 3, 'only active and adjacent image views');
 const old = full();
 fixture.moveGallery(15); await tick(); await pause();
 check(full().length === 3 && old.every(img => !img.isConnected), 'distant image views removed');
 fixture.closeGallery(); await pause(); await tick();
 check(document.querySelectorAll('dialog img').length === 0, 'closing gallery releases image DOM');
 await fixture.openGalleryImage(); await pause();
 check(full().length === 3, 'gallery reopens with selected image and neighbors');
 const carousel = document.querySelector('.carousel');
 check(Math.round(carousel.scrollLeft/carousel.clientWidth) === 15, 'selected image restored');
 fixture.closeGallery(); await pause();
 passed.push('gallery lazy mount, bounded views, cleanup and reopen');
 fixture.setView('dictionary'); await tick();
 check(frames().length === 1, 'dictionary mounts on demand');
 const frame = frames()[0];
 const input = document.querySelector('input');
 input.value = '日本語'; input.dispatchEvent(new Event('input', {bubbles:true}));
 fixture.setView('settings'); await tick();
 fixture.setView('dictionary'); await tick();
 check(frames()[0] === frame && input.value === '日本語', 'dictionary query and frame retained across views');
 passed.push('dictionary lazy mount and state retention');
 await fetch('/results', {method:'POST', body: JSON.stringify({passed})});
} catch(e) {
 await fetch('/results', {method:'POST', body: JSON.stringify({error:String(e)+' '+e.stack, passed})});
}`;

const dir = process.argv[2] || '/tmp/opencode/hoshi-memory-fixture';
const bundle = await build({
    root,
    configFile: false,
    publicDir: false,
    plugins: [
        {
            name: 'memory-fixture',
            resolveId(id) { if (id.startsWith('virtual:')) return '\0' + id; },
            load(id) {
                if (id === '\0virtual:fixture.svelte') return component;
                if (id === '\0virtual:dictionary.svelte') return '<script>let {active} = $props(); let query = $state("");</script><input bind:value={query}><iframe title="dictionary"></iframe>';
                if (id === '\0virtual:memory-test') return testCode;
            },
        },
        svelte(),
    ],
    build: {outDir: dir, emptyOutDir: false, minify: false, rollupOptions: {input: 'virtual:memory-test', output: {entryFileNames: 'test.js'}}},
});
mkdirSync(dir, {recursive:true});
const css = bundle.output.filter(asset => asset.fileName.endsWith('.css')).map(asset => `<link rel="stylesheet" href="${asset.fileName}">`).join('');
writeFileSync(`${dir}/index.html`, '<!doctype html><meta charset="utf-8">'+css+'<script type="module" src="test.js"></script>');
writeFileSync(`${dir}/image.svg`, '<svg xmlns="http://www.w3.org/2000/svg" width="300" height="400"><rect width="300" height="400" fill="gray"/></svg>');
console.log(`Run: GDK_BACKEND=x11 python3 tests/webkit-touch.py ${dir}`);
