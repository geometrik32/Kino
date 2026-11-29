(() => {
  const root = document.querySelector('main.content');
  if (!root || root.dataset.touchTitles || !matchMedia('(hover: none), (pointer: coarse)').matches) return;
  root.dataset.touchTitles = 'ready';

  const selector = '.poster .name';
  const visible = new Set();
  function update(title) {
    const track = title.firstElementChild;
    if (!track) return;
    const overflow = Math.ceil(track.getBoundingClientRect().width - title.clientWidth);
    title.classList.toggle('touch-scrolling', overflow > 2);
    if (overflow > 2) {
      const distance = overflow + 4;
      title.style.setProperty('--touch-scroll-x', String(-distance) + 'px');
      title.style.setProperty('--touch-scroll-duration', String(Math.max(3, distance / 22 + 1.4)) + 's');
    }
  }

  const resize = new ResizeObserver(entries => {
    for (const { target } of entries) {
      if (visible.has(target)) update(target);
    }
  });
  function stop(title) {
    visible.delete(title);
    resize.unobserve(title);
    title.classList.remove('touch-scrolling');
  }
  const viewport = new IntersectionObserver(entries => {
    for (const entry of entries) {
      if (entry.isIntersecting && entry.intersectionRatio >= 0.5) {
        visible.add(entry.target);
        resize.observe(entry.target);
        update(entry.target);
      } else {
        stop(entry.target);
      }
    }
  }, { threshold: 0.5 });

  function titlesIn(node, visit) {
    if (!(node instanceof Element)) return;
    if (node.matches(selector)) visit(node);
    node.querySelectorAll(selector).forEach(visit);
  }
  const updateVisible = () => visible.forEach(update);
  const changes = new MutationObserver(records => {
    if (!root.isConnected) {
      changes.disconnect();
      viewport.disconnect();
      resize.disconnect();
      document.fonts?.removeEventListener('loadingdone', updateVisible);
      return;
    }
    for (const record of records) {
      for (const node of record.removedNodes) {
        titlesIn(node, title => {
          if (root.contains(title)) return;
          viewport.unobserve(title);
          stop(title);
        });
      }
      for (const node of record.addedNodes) {
        if (root.contains(node)) titlesIn(node, title => viewport.observe(title));
      }
      const element = record.target instanceof Element ? record.target : record.target.parentElement;
      const title = element?.closest(selector);
      if (visible.has(title)) update(title);
    }
  });
  changes.observe(root, { childList: true, subtree: true, characterData: true });
  changes.observe(root.parentElement, { childList: true });
  document.fonts?.addEventListener('loadingdone', updateVisible);
  titlesIn(root, title => viewport.observe(title));
})();
