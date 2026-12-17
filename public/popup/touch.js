// Swipe-only recognition. Taps stay on the reader's original scan-on-click path.
window.hoshiTouch = {
    install(element, {
        enabled = () => true,
        nativeTarget = target => target?.closest?.('button, input, textarea, select, label, summary, [contenteditable], [role="button"]'),
        onSwipe = null,
    }) {
        const pointers = new Set();
        const listeners = [];
        let gesture = null;
        let suppressMouseUntil = 0;

        function resetMouse() {
            suppressMouseUntil = 0;
        }

        function suppressMouse() {
            suppressMouseUntil = performance.now() + 800;
        }

        function cancel() {
            if (!gesture) return;
            gesture = null;
        }

        function down(event) {
            if (event.pointerType === 'mouse') {
                resetMouse();
                return;
            }
            if (!enabled() || !['touch', 'pen'].includes(event.pointerType)) return;
            // Leave pen barrel/eraser buttons to the existing context-menu controls.
            if (event.button !== 0) {
                resetMouse();
                return;
            }
            pointers.add(event.pointerId);
            if (pointers.size !== 1 || event.isPrimary === false) {
                suppressMouse();
                cancel();
                return;
            }
            // A button tapped immediately after a word/swipe must still work.
            if (nativeTarget(event.target)) {
                resetMouse();
                return;
            }
            // Do not swallow compatibility mouse events for a tap, including slow
            // taps, pen input and platforms that cancel a pointer before clicking.
            resetMouse();
            gesture = {
                id: event.pointerId,
                x: event.clientX,
                y: event.clientY,
                time: performance.now(),
                distance: 0,
                vertical: false,
            };
        }

        function move(event) {
            if (event.pointerType === 'mouse') resetMouse();
            if (gesture?.id !== event.pointerId) return;
            gesture.distance = Math.max(gesture.distance,
                Math.hypot(event.clientX - gesture.x, event.clientY - gesture.y));
            // A vertical scroll must never become a page turn after drifting sideways.
            if (gesture.distance > 12 && Math.abs(event.clientY - gesture.y) > Math.abs(event.clientX - gesture.x) * 1.2) {
                gesture.vertical = true;
            }
        }

        function up(event) {
            pointers.delete(event.pointerId);
            if (gesture?.id !== event.pointerId) {
                if (suppressMouseUntil) suppressMouse();
                return;
            }
            move(event);
            const start = gesture;
            gesture = null;
            const dx = event.clientX - start.x;
            const dy = event.clientY - start.y;
            const elapsed = performance.now() - start.time;
            const threshold = Math.max(36, Math.min(96, window.innerWidth * 0.06));
            if (onSwipe && !start.vertical && elapsed < 1200 && Math.abs(dx) >= threshold && Math.abs(dx) > Math.abs(dy) * 1.4) {
                suppressMouse();
                if (event.cancelable) event.preventDefault();
                onSwipe(dx < 0 ? 'left' : 'right');
            } else {
                resetMouse();
            }
        }

        function cancelled(event) {
            pointers.delete(event.pointerId);
            if (gesture?.id === event.pointerId) cancel();
        }

        function mouse(event) {
            if (event.type === 'contextmenu' && gesture) {
                // Let a native long press cancel lookup rather than looking up on release.
                resetMouse();
                cancel();
                return;
            }
            if (performance.now() >= suppressMouseUntil) return;
            // Keyboard activation and a real mouse are not compatibility touch events.
            if (event.type === 'click' && event.detail === 0 && !event.pointerType) return;
            event.preventDefault();
            event.stopImmediatePropagation();
        }

        function listen(target, type, handler) {
            target.addEventListener(type, handler, {capture: true, passive: false});
            listeners.push(() => target.removeEventListener(type, handler, true));
        }

        listen(element, 'pointerdown', down);
        listen(window, 'pointermove', move);
        listen(window, 'pointerup', up);
        listen(window, 'pointercancel', cancelled);
        // lostpointercapture can follow a successful pointerup; it is not another release.
        listen(window, 'lostpointercapture', event => {
            if (gesture?.id === event.pointerId) cancelled(event);
        });
        for (const type of ['mousedown', 'mousemove', 'mouseup', 'click', 'dblclick', 'auxclick', 'contextmenu']) {
            listen(window, type, mouse);
        }
        listen(window, 'blur', () => {
            pointers.clear();
            resetMouse();
            cancel();
        });

        return () => {
            cancel();
            pointers.clear();
            for (const remove of listeners) remove();
        };
    },
};
