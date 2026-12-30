// Delegate to the player because prompts appear and disappear during playback.
for (const player of document.querySelectorAll('.player')) {
    if (player.dataset.swipeReady) continue;
    player.dataset.swipeReady = '1';
    let swipe;
    const reset = () => {
        if (swipe) swipe.card.style.removeProperty('translate');
        swipe = null;
    };
    player.addEventListener('touchstart', event => {
        reset();
        const card = event.target.closest('.p-next-card, .p-skip-btn');
        if (!card || event.touches.length !== 1) return;
        const {clientX: x, clientY: y, identifier: id} = event.touches[0];
        swipe = {card, x, y, id};
    }, {passive: true});
    player.addEventListener('touchmove', event => {
        if (!swipe) return;
        if (event.touches.length !== 1) return reset();
        const dx = event.touches[0].clientX - swipe.x;
        const dy = event.touches[0].clientY - swipe.y;
        if (Math.abs(dy) > Math.max(12, Math.abs(dx))) return reset();
        if (Math.abs(dx) < 10) return;
        if (event.cancelable) event.preventDefault();
        swipe.card.style.translate = dx + 'px 0';
    }, {passive: false});
    player.addEventListener('touchend', event => {
        if (!swipe) return;
        const {card, x, y, id} = swipe;
        reset();
        const end = event.changedTouches[0];
        if (!end || end.identifier !== id || !card.isConnected) return;
        const dx = Math.abs(end.clientX - x);
        if (dx < 48 || dx < 1.5 * Math.abs(end.clientY - y)) return;
        // Suppress the synthetic tap on the action underneath the finger.
        if (event.cancelable) event.preventDefault();
        card.querySelector('.p-next-close')?.click();
    }, {passive: false});
    player.addEventListener('touchcancel', reset, {passive: true});
}
