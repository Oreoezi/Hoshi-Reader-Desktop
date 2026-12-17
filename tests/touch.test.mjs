import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const source = path => readFileSync(new URL(`../${path}`, import.meta.url), 'utf8');

function eventTarget() {
    const listeners = new Map();
    return {
        addEventListener(type, fn) {
            const handlers = listeners.get(type) ?? [];
            handlers.push(fn);
            listeners.set(type, handlers);
        },
        removeEventListener(type, fn) {
            listeners.set(type, (listeners.get(type) ?? []).filter(handler => handler !== fn));
        },
        dispatch(event) {
            for (const fn of listeners.get(event.type) ?? []) {
                fn(event);
                if (event.stopped) break;
            }
        },
    };
}

function target(selector = '') {
    return {
        closest(selectors) { return selectors.split(',').some(s => s.trim() === selector) ? this : null; },
    };
}

function harness(options = {}) {
    let now = 0;
    const window = eventTarget();
    const document = eventTarget();
    document.documentElement = { ...eventTarget(), classList: { toggle() {}, remove() {} } };
    document.elementFromPoint = () => word;
    window.getSelection = () => ({ isCollapsed: true });
    window.innerWidth = 1000;
    const log = [];
    const messages = [];
    const timers = [];
    const selected = [];
    const selection = {
        selection: null,
        clearSelection() { this.selection = null; },
        selectText(x, y) { selected.push([x, y]); return options.hit !== false; },
        getCharacterAtPoint() { return options.character; },
    };
    window.hoshiSelection = selection;
    const context = vm.createContext({
        window, document, Element: Object, performance: { now: () => now },
        URLSearchParams, location: { search: `?mod=Shift&cl=${options.clickLookup ?? 'left'}&sl=16` },
        navigator: { userAgent: 'Linux' },
        parent: { postMessage: message => messages.push(message) },
        setTimeout(fn) { timers.push(fn); }, clearTimeout() {},
    });
    vm.runInContext(source('public/popup/touch.js'), context);
    const uninstall = window.hoshiTouch.install(document, {
        onSwipe: side => log.push(side),
        ...options,
    });
    const word = target();
    function emit(type, data = {}) {
        const event = {
            type, pointerType: 'touch', pointerId: 1, isPrimary: true, button: 0,
            clientX: 300, clientY: 200, target: word, cancelable: true, detail: 1, buttons: 0,
            preventDefault() { this.defaultPrevented = true; },
            stopImmediatePropagation() { this.stopped = true; },
            ...data,
        };
        window.dispatch(event);
        if (!event.stopped) document.dispatch(event);
        return event;
    }
    return {
        emit, log, messages, selected, selection, window, document, word, uninstall,
        tick(ms) { now += ms; },
        flush() { while (timers.length) timers.shift()(); },
        reader() { uninstall(); vm.runInContext(source('src/reader/input.js'), context); window.hoshiInput.paginated = true; },
        tap(data = {}) {
            emit('pointerdown', data);
            emit('pointerup', data);
            for (const type of ['mousemove', 'mousedown', 'mouseup', 'click']) emit(type, data);
        },
    };
}

test('taps leave all compatibility mouse events on the original click path', () => {
    for (const elapsed of [100, 700, 1500]) {
        const h = harness();
        assert.equal(h.emit('pointerdown').defaultPrevented, undefined);
        h.tick(elapsed);
        assert.equal(h.emit('pointerup', { clientX: 305, clientY: 204 }).defaultPrevented, undefined);
        h.emit('lostpointercapture');
        for (const type of ['mousemove', 'mousedown', 'mouseup', 'click', 'dblclick']) {
            assert.equal(h.emit(type).stopped, undefined, type);
        }
        assert.deepEqual(h.log, []);
    }
});

for (const [side, clientX] of [['left', 160], ['right', 440]]) {
    test(`horizontal ${side} swipe turns once without a lookup`, () => {
        const h = harness();
        h.emit('pointerdown');
        h.tick(200);
        h.emit('pointermove', { clientX, clientY: 212 });
        h.emit('pointerup', { clientX, clientY: 212 });
        assert.deepEqual(h.log, [side]);
        for (const type of ['mousedown', 'mouseup', 'click']) assert.equal(h.emit(type).stopped, true);
    });
}

test('small, diagonal and out-and-back drags do not turn pages or replace native input', () => {
    for (const [x, y, endX, endY] of [[320, 200, 320, 200], [400, 300, 400, 300], [400, 200, 300, 200]]) {
        const h = harness();
        h.emit('pointerdown');
        h.emit('pointermove', { clientX: x, clientY: y });
        h.emit('pointerup', { clientX: endX, clientY: endY });
        assert.deepEqual(h.log, []);
        assert.equal(h.emit('click').stopped, undefined);
    }
});

test('vertical-first scroll remains a scroll even if it drifts horizontally', () => {
    const h = harness();
    h.emit('pointerdown');
    assert.equal(h.emit('pointermove', { clientY: 250 }).defaultPrevented, undefined);
    h.emit('pointerup', { clientX: 450, clientY: 250 });
    assert.deepEqual(h.log, []);
});

test('slow drags and long stationary presses never turn pages', () => {
    for (const clientX of [150, 300]) {
        const h = harness();
        h.emit('pointerdown');
        h.tick(1400);
        h.emit('pointerup', {clientX});
        assert.deepEqual(h.log, []);
    }
});

test('multitouch cancels the gesture until every finger is lifted', () => {
    const h = harness();
    h.emit('pointerdown');
    h.emit('pointerdown', { pointerId: 2, isPrimary: false });
    h.tick(1000);
    h.emit('pointerup', { pointerId: 2 });
    h.emit('pointerup');
    assert.deepEqual(h.log, []);
    assert.equal(h.emit('click').stopped, true);
    h.emit('pointerdown');
    h.emit('pointerup');
    assert.deepEqual(h.log, []);
    assert.equal(h.emit('click').stopped, undefined);
});

test('pointer cancellation and blur do not swallow a subsequent native click', () => {
    for (const type of ['pointercancel', 'blur']) {
        const h = harness();
        h.emit('pointerdown');
        h.emit(type);
        h.emit('pointerup');
        assert.deepEqual(h.log, []);
        assert.equal(h.emit('click').stopped, undefined);
    }
});

test('long presses never turn pages and context menus cancel gesture recognition', () => {
    for (const contextmenu of [false, true]) {
        const h = harness();
        h.emit('pointerdown');
        h.tick(700);
        if (contextmenu) assert.equal(h.emit('contextmenu').stopped, undefined);
        h.emit('pointerup');
        assert.deepEqual(h.log, []);
        assert.equal(h.emit('contextmenu').stopped, undefined);
    }
});

test('native control immediately after a handled gesture is not suppressed', () => {
    const h = harness();
    h.emit('pointerdown');
    h.emit('pointerup', { clientX: 150 });
    const button = target('button');
    h.emit('pointerdown', { target: button });
    h.emit('pointerup', { target: button });
    for (const type of ['mousedown', 'mouseup', 'click']) {
        assert.equal(h.emit(type, { target: button }).stopped, undefined);
    }
    assert.deepEqual(h.log, ['left']);
});

test('real mouse and keyboard activation work immediately after touch', () => {
    const h = harness();
    h.emit('pointerdown');
    h.emit('pointerup');
    assert.equal(h.emit('click', { pointerType: '', detail: 0 }).stopped, undefined);
    h.emit('pointerdown', { pointerType: 'mouse' });
    assert.equal(h.emit('mousedown', { pointerType: '' }).stopped, undefined);
});

test('pen taps and barrel buttons stay native; pen swipes still turn pages', () => {
    const h = harness();
    h.emit('pointerdown', { pointerType: 'pen' });
    h.emit('pointerup', { pointerType: 'pen' });
    assert.equal(h.emit('mouseup', { sourceCapabilities: { firesTouchEvents: false } }).stopped, undefined);
    assert.deepEqual(h.log, []);
    h.emit('pointerdown', { pointerType: 'pen' });
    h.emit('pointerup', { pointerType: 'pen', clientX: 450 });
    assert.deepEqual(h.log, ['right']);
    const barrel = harness();
    barrel.emit('pointerdown', { pointerType: 'pen', button: 2 });
    barrel.emit('pointerup', { pointerType: 'pen', button: 2 });
    assert.deepEqual(barrel.log, []);
});

test('disabled helper and disposed helper leave native input alone', () => {
    for (const dispose of [false, true]) {
        const h = harness({ enabled: () => dispose });
        if (dispose) h.uninstall();
        h.emit('pointerdown');
        h.emit('pointerup');
        assert.equal(h.emit('click').stopped, undefined);
        assert.deepEqual(h.log, []);
    }
});

test('reader taps honor scan-on-click: on looks up once, off does not look up', () => {
    for (const clickLookup of ['left', 'off']) {
        const h = harness({ clickLookup });
        h.reader();
        h.tap();
        h.flush();
        assert.equal(h.selected.length, clickLookup === 'left' ? 1 : 0);
        assert.deepEqual(h.messages.map(m => m.hoshi), clickLookup === 'left' ? ['press', 'release'] : ['press', 'lookup-miss', 'release']);
    }
});

test('reader taps still work when only compatibility mouse events are delivered', () => {
    const h = harness();
    h.reader();
    h.emit('mousedown');
    h.emit('mouseup');
    h.flush();
    assert.equal(h.selected.length, 1);
});

test('reader slow taps and pointer-cancelled native clicks use the original handler', () => {
    for (const cancelled of [false, true]) {
        const h = harness();
        h.reader();
        h.emit('pointerdown');
        h.tick(900);
        h.emit(cancelled ? 'pointercancel' : 'pointerup');
        h.emit('mousedown');
        h.emit('mouseup');
        h.flush();
        assert.equal(h.selected.length, 1);
    }
});

test('reader blank and repeated word taps dismiss without changing pages', () => {
    for (const repeat of [false, true]) {
        const character = { node: {}, offset: 3 };
        const h = harness({ hit: false, character });
        h.reader();
        if (repeat) h.selection.selection = { startNode: character.node, startOffset: character.offset };
        h.tap();
        h.flush();
        assert.deepEqual(h.messages.map(m => m.hoshi), ['press', 'lookup-miss', 'release']);
        assert.equal(h.selected.length, repeat ? 0 : 1);
    }
});

test('reader links are routed once and images retain their native click', () => {
    for (const selector of ['a[href]', 'img.block-img']) {
        const h = harness();
        h.reader();
        const el = target(selector);
        el.href = 'book://localhost/chapter2';
        h.tap({ target: el });
        h.flush();
        assert.equal(h.selected.length, 0);
        assert.equal(h.messages.filter(m => m.hoshi === 'link').length, selector === 'a[href]' ? 1 : 0);
        assert.equal(h.emit('click', { target: el }).stopped, undefined);
    }
});

test('reader emits physical swipe direction, respecting LTR/RTL page preferences in parent', () => {
    const h = harness();
    h.reader();
    h.emit('pointerdown');
    h.emit('pointerup', { clientX: 150 });
    assert.equal(h.messages.find(m => m.hoshi === 'touch-turn').side, 'left');
    assert.equal(h.selected.length, 0);
    const block = source('src/lib/Reader.svelte').split('case "touch-turn":')[1].split('break;')[0];
    for (const vertical of [false, true]) {
        for (const reversePageVertical of [false, true]) {
            for (const side of ['left', 'right']) {
                let turned;
                vm.runInNewContext(block, {
                    m: { side }, vertical, hotkeyConfig: { reversePageVertical },
                    closePopups() {}, postTurn: dir => { turned = dir; },
                });
                const reverse = vertical && reversePageVertical;
                assert.equal(turned, (side === 'left') !== reverse ? 'forward' : 'backward');
            }
        }
    }
});
