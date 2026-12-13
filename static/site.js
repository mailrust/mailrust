// SPDX-License-Identifier: AGPL-3.0-only
// mailrust.com, the product site: theme, "copy", the lines, the first screen, the instrument, prices.
(() => {
  'use strict';
  const root = document.documentElement;
  // Styles that need the script (the instrument's stage, things coming into view) wait for this.
  root.classList.add('js');
  const system = window.matchMedia('(prefers-color-scheme: dark)');
  // Reduced motion: no tilt, no smooth scrolling.
  const still = window.matchMedia('(prefers-reduced-motion: reduce)').matches;

  // ── Theme ─────────────────────────────────────────────────────────────
  // The person's choice is the product cookie: the site and the mail sign-in on one address
  // show in one theme. No choice made means as in the system.
  const cookie = (name) => (document.cookie.match(new RegExp(`(?:^|; )${name}=([^;]*)`)) || [])[1] || '';
  const saved = cookie('mailrust_theme');
  if ((saved === 'dark' || saved === 'light') && !root.dataset.theme) root.dataset.theme = saved;
  const dark = () => (root.dataset.theme ? root.dataset.theme === 'dark' : system.matches);

  document.querySelectorAll('[data-theme-toggle]').forEach((button) => {
    button.addEventListener('click', () => {
      const next = dark() ? 'light' : 'dark';
      root.dataset.theme = next;
      document.cookie = `mailrust_theme=${next}; path=/; max-age=31536000; samesite=lax`;
    });
  });

  // ── Counters ─────────────────────────────────────────────────────────
  // Google Analytics and Yandex Metrica only on mailrust.com: the server puts the
  // ids in (`data-ga`, `data-ym`), customers' installations have none. Right away, without
  // a consent banner. Metrica without `defer: true`: with it, it does not count
  // the page view by itself, and the report has no visits.
  const counted = (src) => {
    const tag = document.createElement('script');
    tag.async = true;
    tag.src = src;
    document.head.append(tag);
  };
  const { ga, ym } = root.dataset;
  if (ga) {
    window.dataLayer = window.dataLayer || [];
    window.gtag = function gtag() { window.dataLayer.push(arguments); };
    window.gtag('js', new Date());
    window.gtag('config', ga);
    counted(`https://www.googletagmanager.com/gtag/js?id=${encodeURIComponent(ga)}`);
  }
  if (ym) {
    const id = Number(ym);
    window.ym = window.ym || function ymQueue() { (window.ym.a = window.ym.a || []).push(arguments); };
    window.ym.l = Date.now();
    counted(`https://mc.yandex.ru/metrika/tag.js?id=${id}`);
    window.ym(id, 'init', {
      ssr: true, webvisor: true, clickmap: true, ecommerce: 'dataLayer',
      referrer: document.referrer, url: location.href, accurateTrackBounce: true, trackLinks: true,
    });
  }

  // ── "Copy" ────────────────────────────────────────────────────
  document.querySelectorAll('[data-copy]').forEach((button) => {
    const box = button.closest('.cmd');
    const text = box && box.querySelector('[data-copy-text]');
    const label = button.querySelector('span');
    if (!text || !label) return;
    const idle = label.textContent;
    button.addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText(text.textContent.trim());
      } catch (e) {
        // No clipboard access: select the text so the person copies it themselves.
        const range = document.createRange();
        range.selectNodeContents(text);
        const picked = getSelection();
        picked.removeAllRanges();
        picked.addRange(range);
        return;
      }
      label.textContent = button.dataset.copied || idle;
      button.classList.add('is-done');
      setTimeout(() => { label.textContent = idle; button.classList.remove('is-done'); }, 1600);
    });
  });

  // ── First screen ──────────────────────────────────────────────────────
  // The window straightens as the page scrolls: `--tilt` goes from 1 to 0 over the
  // first screen. Not with reduced motion.
  const tilt = document.querySelector('[data-tilt]');
  if (tilt && !still) {
    let queued = false;
    const turn = () => {
      queued = false;
      tilt.style.setProperty('--tilt', String(Math.max(0, 1 - window.scrollY / (window.innerHeight * 0.8))));
    };
    window.addEventListener('scroll', () => { if (!queued) { queued = true; requestAnimationFrame(turn); } }, { passive: true });
    turn();
  }

  // ── The instrument: one window, eight tools ───────────────────────────
  // On a wide screen the stage is tall and how far it is scrolled picks the tool; a
  // click on a tool scrolls to its place. Where the stage is not tall (a narrow
  // screen), a click simply shows the tool.
  const tools = document.querySelector('[data-tools]');
  const track = document.querySelector('[data-tools-track]');
  if (tools && track) {
    const items = [...tools.querySelectorAll('[data-tool]')];
    const shots = [...track.querySelectorAll('[data-shot]')];
    const count = track.querySelector('[data-tools-count]');
    const address = track.querySelector('[data-tools-address]');
    const total = String(items.length).padStart(2, '0');
    let current = 0;
    const show = (index) => {
      if (index === current) return;
      current = index;
      items.forEach((item, at) => item.classList.toggle('is-on', at === index));
      shots.forEach((shot, at) => shot.classList.toggle('is-on', at === index));
      if (count) count.textContent = `${String(index + 1).padStart(2, '0')} / ${total}`;
      if (address) address.textContent = items[index].dataset.path;
    };
    const tall = () => track.offsetHeight > window.innerHeight * 1.5;
    const travel = () => track.offsetHeight - window.innerHeight;
    let queued = false;
    const follow = () => {
      queued = false;
      if (!tall()) return;
      const part = Math.min(0.999, Math.max(0, -track.getBoundingClientRect().top / travel()));
      show(Math.floor(part * items.length));
    };
    window.addEventListener('scroll', () => { if (!queued) { queued = true; requestAnimationFrame(follow); } }, { passive: true });
    items.forEach((item, index) => item.querySelector('button').addEventListener('click', () => {
      if (!tall()) { show(index); return; }
      const top = window.scrollY + track.getBoundingClientRect().top + ((index + 0.5) / items.length) * travel();
      window.scrollTo({ top, behavior: still ? 'auto' : 'smooth' });
    }));
    follow();
  }

  // ── Things coming into view ───────────────────────────────────────────
  const reveal = document.querySelectorAll('[data-reveal]');
  if (reveal.length && 'IntersectionObserver' in window) {
    const watch = new IntersectionObserver((entries) => entries.forEach((entry) => {
      if (!entry.isIntersecting) return;
      entry.target.classList.add('is-in');
      watch.unobserve(entry.target);
    }), { threshold: 0.2 });
    reveal.forEach((element) => watch.observe(element));
  } else {
    reveal.forEach((element) => element.classList.add('is-in'));
  }

  // ── Documentation ─────────────────────────────────────────────────────
  const article = document.querySelector('[data-docs-article]');
  if (article) {
    // "Copy" on every code block.
    article.querySelectorAll('pre').forEach((pre) => {
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'copy';
      button.textContent = 'Copy';
      button.addEventListener('click', async () => {
        try {
          await navigator.clipboard.writeText(pre.querySelector('code') ? pre.querySelector('code').textContent : pre.textContent);
          button.textContent = 'Copied';
          setTimeout(() => { button.textContent = 'Copy'; }, 1600);
        } catch (e) { /* no clipboard: it selects the text itself */ }
      });
      pre.append(button);
    });

    // "On this page": the section being read is highlighted.
    const toc = document.querySelector('[data-docs-toc]');
    if (toc) {
      const links = new Map([...toc.querySelectorAll('a')].map((a) => [a.getAttribute('href').slice(1), a]));
      const heads = [...article.querySelectorAll('h2[id], h3[id]')];
      const visible = new Set();
      const mark = () => {
        const top = heads.find((h) => visible.has(h.id));
        links.forEach((a, id) => a.classList.toggle('is-on', Boolean(top) && id === top.id));
      };
      const watcher = new IntersectionObserver((entries) => {
        entries.forEach((e) => (e.isIntersecting ? visible.add(e.target.id) : visible.delete(e.target.id)));
        mark();
      }, { rootMargin: '-80px 0px -60% 0px' });
      heads.forEach((h) => watcher.observe(h));
    }
  }

  // On a phone the section tree is collapsed: the text comes first.
  const menu = document.querySelector('.docs__menu');
  if (menu && window.matchMedia('(max-width: 860px)').matches) menu.open = false;

  // Search: everything there is fits in one file; we search right in the browser.
  const search = document.querySelector('[data-docs-search]');
  if (search) {
    const input = search.querySelector('[data-docs-query]');
    const found = search.querySelector('[data-docs-found]');
    let index = null;
    let picked = -1;
    const load = () => index || (index = fetch('/docs/search.json').then((r) => r.json()).catch(() => []));
    const escape = (text) => text.replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c]);
    const light = (text, words) => words.reduce((out, w) => out.replace(new RegExp(`(${w.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')})`, 'ig'), '<mark>$1</mark>'), escape(text));
    const show = async () => {
      const query = input.value.trim().toLowerCase();
      if (query.length < 2) { found.hidden = true; return; }
      const words = query.split(/\s+/).filter(Boolean);
      const items = await load();
      const hits = [];
      items.forEach((page) => {
        const has = (text) => words.every((w) => text.toLowerCase().includes(w));
        if (has(page.title)) hits.push({ score: 3, url: page.url, title: page.title, where: page.section });
        page.headings.forEach(([id, text]) => {
          if (has(text)) hits.push({ score: 2, url: `${page.url}#${id}`, title: text, where: `${page.section} · ${page.title}` });
        });
        if (!has(page.title) && has(page.text)) hits.push({ score: 1, url: page.url, title: page.title, where: page.section });
      });
      hits.sort((a, b) => b.score - a.score);
      picked = -1;
      found.innerHTML = hits.length
        ? hits.slice(0, 12).map((h) => `<a class="docs__hit" href="${h.url}">${light(h.title, words)}<small>${escape(h.where)}</small></a>`).join('')
        : `<p class="docs__empty">${escape(found.dataset.nothing || 'Nothing found')}</p>`;
      found.hidden = false;
    };
    input.addEventListener('focus', load);
    input.addEventListener('input', show);
    input.addEventListener('keydown', (event) => {
      const hits = [...found.querySelectorAll('.docs__hit')];
      if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
        event.preventDefault();
        picked = Math.max(0, Math.min(hits.length - 1, picked + (event.key === 'ArrowDown' ? 1 : -1)));
        hits.forEach((h, i) => h.classList.toggle('is-on', i === picked));
      } else if (event.key === 'Enter' && hits.length) {
        event.preventDefault();
        location.href = hits[Math.max(picked, 0)].href;
      } else if (event.key === 'Escape') {
        found.hidden = true;
        input.blur();
      }
    });
    document.addEventListener('click', (event) => { if (!search.contains(event.target)) found.hidden = true; });
    document.addEventListener('keydown', (event) => {
      if (event.key === '/' && document.activeElement !== input && !/input|textarea/i.test(document.activeElement.tagName)) {
        event.preventDefault();
        input.focus();
      }
    });
  }

  // ── Price slider ──────────────────────────────────────────────────────
  // The stops, their prices and the ranges come counted from the server (data-price).
  // The slider picks a stop; the field takes any number and is counted by the same
  // ranges (`price_cents` in polar.rs, the one place the price is written).
  const priced = document.querySelector('[data-price]');
  if (priced) {
    let table = null;
    try { table = JSON.parse(priced.dataset.price); } catch (error) { table = null; }
    const slider = priced.querySelector('[data-slider]');
    const count = priced.querySelector('[data-boxes]');
    if (table && slider && count) {
      const dollars = (cents) => {
        const whole = Math.floor(cents / 100).toLocaleString('en-US');
        return cents % 100 ? `$${whole}.${String(cents % 100).padStart(2, '0')}` : `$${whole}`;
      };
      const month = (boxes) => {
        let left = boxes, below = 0, total = 0;
        for (const tier of table.tiers) {
          const upto = tier.upto == null ? Infinity : tier.upto;
          const here = Math.min(left, upto - below);
          total += here * tier.cents;
          left -= here;
          below = upto;
          if (left <= 0) break;
        }
        return total;
      };
      const clamp = (boxes) => Math.min(table.max, Math.max(table.min, Math.round(boxes) || table.min));
      const show = (boxes) => {
        const cents = month(boxes);
        const step = { boxes, year_full: dollars(cents * 12) };
        const fill = (template) => template.replaceAll('{boxes}', step.boxes).replaceAll('{full}', step.year_full);
        slider.setAttribute('aria-valuetext', String(boxes));
        priced.querySelector('[data-price-year]').textContent = dollars(cents * table.year_months);
        priced.querySelector('[data-price-month]').textContent = dollars(cents);
        const year = priced.querySelector('[data-per-year]');
        year.textContent = fill(year.dataset.template);
        const perMonth = priced.querySelector('[data-per-month]');
        perMonth.textContent = fill(perMonth.dataset.template);
        // What one more adds: the rate of the range the next mailbox falls into.
        const next = priced.querySelector('[data-next]');
        if (next) next.textContent = next.dataset.template.replaceAll('{next}', dollars(month(boxes + 1) - cents));
        priced.querySelectorAll('[data-buy]').forEach((link) => {
          link.href = `/buy?plan=business&interval=${link.dataset.buy}&boxes=${boxes}`;
        });
      };
      // The slider stands at the last stop not above the typed number.
      const place = (boxes) => {
        let at = 0;
        table.steps.forEach((step, index) => { if (step.boxes <= boxes) at = index; });
        slider.value = String(at);
      };
      slider.addEventListener('input', () => {
        const step = table.steps[Number(slider.value)] || table.steps[table.start];
        count.value = String(step.boxes);
        show(step.boxes);
      });
      // While typing, only a number in range is shown; leaving the field puts it in range.
      count.addEventListener('input', () => {
        const typed = Number(count.value);
        if (Number.isInteger(typed) && typed >= table.min && typed <= table.max) { place(typed); show(typed); }
      });
      count.addEventListener('change', () => {
        const boxes = clamp(Number(count.value));
        count.value = String(boxes);
        place(boxes);
        show(boxes);
      });
      show(clamp(Number(count.value)));
    }
  }
})();

/* Questions open and close with their height, not with a jump. The answer's
   box is measured, then animated between zero and its own height. */
(() => {
  if (matchMedia('(prefers-reduced-motion: reduce)').matches) return;
  for (const item of document.querySelectorAll('.faq__item')) {
    const summary = item.querySelector('summary');
    const body = item.querySelector('.faq__body');
    if (!summary || !body) continue;
    let run = null;
    summary.addEventListener('click', (event) => {
      event.preventDefault();
      const opening = !item.open || item.dataset.closing === '1';
      const from = item.open ? body.getBoundingClientRect().height : 0;
      if (run) run.cancel();
      if (opening) {
        delete item.dataset.closing;
        item.open = true;
        const to = body.scrollHeight;
        run = body.animate({ height: [from + 'px', to + 'px'], opacity: [from ? 1 : 0, 1] }, { duration: 380, easing: 'cubic-bezier(.2,.7,.2,1)' });
      } else {
        item.dataset.closing = '1';
        run = body.animate({ height: [from + 'px', '0px'], opacity: [1, 0] }, { duration: 300, easing: 'cubic-bezier(.4,0,.2,1)' });
        run.onfinish = () => { item.open = false; delete item.dataset.closing; };
      }
      run.addEventListener('finish', () => { run = null; });
    });
  }
})();

// The product list in the site menu: a click opens and closes it (touch screens and
// Safari, where a button does not take focus); Esc or a click elsewhere closes it.
(() => {
  const group = document.querySelector('[data-nav-group]');
  if (!group) return;
  const trigger = group.querySelector('[data-nav-trigger]');
  const set = (open) => { group.classList.toggle('is-open', open); trigger.setAttribute('aria-expanded', String(open)); };
  trigger.addEventListener('click', () => set(!group.classList.contains('is-open')));
  document.addEventListener('click', (event) => { if (!group.contains(event.target)) set(false); });
  document.addEventListener('keydown', (event) => { if (event.key === 'Escape' && group.classList.contains('is-open')) { set(false); trigger.focus(); } });
})();
