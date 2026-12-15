// SPDX-License-Identifier: AGPL-3.0-only
// ═══════════════════════════════════════════════════════════════════════
// mailrust: the interface script.
//
// The server builds the pages and they work without this file: a message
// opens via a link, an action goes as a form. The script only removes
// needless waiting and adds what markup cannot do: opening a
// message without a reload, keyboard selection, draft
// autosave, our own dialogs instead of the system ones.
//
// All the code is here; there is none in the markup at all. That lets the
// security header forbid inline scripts: an email's markup, however its
// sender built it, runs nothing.
//
// Almost everything is listened to on the document, not on the elements themselves: half
// the interface (message, editor) is replaced on the fly, and a handler
// attached to an element would disappear along with it.
// ═══════════════════════════════════════════════════════════════════════

(() => {
  'use strict';

  const root = document.documentElement;
  const $ = (selector, scope = document) => scope.querySelector(selector);
  const $$ = (selector, scope = document) => Array.from(scope.querySelectorAll(selector));

  // The words the script says come from the server in the page's language.
  let words = {};
  try { words = JSON.parse($('#words').textContent); } catch (e) { words = {}; }

  const app = $('[data-app]');

  // ── Look and time zone cookies ────────────────────────────────────────

  const cookie = {
    get(name) {
      const hit = document.cookie.split('; ').find((pair) => pair.startsWith(name + '='));
      return hit ? decodeURIComponent(hit.slice(name.length + 1)) : '';
    },
    set(name, value) {
      document.cookie = `${name}=${encodeURIComponent(value)}; path=/; max-age=31536000; samesite=lax`;
    },
  };

  // The person's time zone. The server computes "today", "tomorrow morning" and message
  // times in it, not in its own, but it can only learn it from the browser.
  try {
    const zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
    if (zone && cookie.get('mailrust_tz') !== zone) {
      const first = !cookie.get('mailrust_tz');
      cookie.set('mailrust_tz', zone);
      // First visit from this browser: the page is already drawn in the server's
      // zone. We redraw once; after that the cookie travels with the request.
      if (first && (app || $('[data-zone-first]')) && !sessionStorage.getItem('mailrust-tz-set')) {
        sessionStorage.setItem('mailrust-tz-set', '1');
        location.reload();
        return;
      }
    }
  } catch (e) { /* without a zone the server shows time in its own */ }

  // Theme and density used to live in browser storage and were set by a script in
  // the head. Now the server sets them from a cookie; the old choice is moved over once.
  [['mailrust_theme', 'mailrust-theme', 'theme'], ['mailrust_density', 'mailrust-density', 'density']]
    .forEach(([name, legacy, attr]) => {
      if (cookie.get(name)) return;
      let old = '';
      try { old = localStorage.getItem(legacy) || ''; } catch (e) { old = ''; }
      if (!old) return;
      cookie.set(name, old);
      root.dataset[attr] = old;
    });

  // ── Our own dialog instead of the system confirm and prompt ───────────

  const dialog = $('[data-dialog]');

  function ask({ title, text = '', input = null, yes = '' }) {
    return new Promise((resolve) => {
      if (!dialog || !dialog.showModal) {
        // A very old browser: we ask the way it can.
        if (input !== null) return resolve(window.prompt(title, input));
        return resolve(window.confirm(title) ? '' : null);
      }

      const field = $('[data-dialog-input]', dialog);
      const body = $('[data-dialog-text]', dialog);
      $('[data-dialog-title]', dialog).textContent = title;
      body.textContent = text;
      body.hidden = !text;
      field.hidden = input === null;
      field.value = input === null ? '' : input;
      $('[data-dialog-yes]', dialog).textContent = yes || words.dialog_ok || 'OK';

      dialog.returnValue = 'no';
      dialog.addEventListener('close', () => {
        resolve(dialog.returnValue === 'yes' ? field.value : null);
      }, { once: true });

      dialog.showModal();
      if (input !== null) field.select();
    });
  }

  // A form or button with a question: ask first, then submit.
  document.addEventListener('submit', (event) => {
    const form = event.target;
    const button = event.submitter;
    const holder = button && button.dataset.confirm ? button : (form.dataset.confirm ? form : null);
    if (!holder || form.dataset.confirmed === '1') {
      delete form.dataset.confirmed;
      return;
    }

    event.preventDefault();
    event.stopImmediatePropagation();
    // A note can stand under the question, with a number in it: "recipients:
    // 1,204". The number is taken from the screen at the moment of asking, not from the markup.
    const count = holder.dataset.confirmCount && $(holder.dataset.confirmCount);
    const text = (holder.dataset.confirmText || '').replace('{n}', count ? count.textContent.trim() : '');
    ask({ title: holder.dataset.confirm, text, yes: holder.dataset.confirmYes }).then((answer) => {
      if (answer === null) return;
      form.dataset.confirmed = '1';
      form.requestSubmit(button || undefined);
    });
  }, true);

  // A dangerous message file: ask first, then save. A program saved
  // with one click is exactly what the sender is counting on.
  document.addEventListener('click', (event) => {
    const link = event.target.closest && event.target.closest('a[data-risk-ask]');
    if (!link) return;
    if (link.dataset.asked === '1') {
      delete link.dataset.asked;
      return;
    }
    event.preventDefault();
    event.stopImmediatePropagation();
    ask({ title: link.dataset.riskAsk, text: link.dataset.riskText || '', yes: link.dataset.riskYes }).then((answer) => {
      if (answer === null) return;
      link.dataset.asked = '1';
      link.click();
    });
  }, true);

  // Antivirus: the page itself asks about the open message's files it has not
  // seen yet: the message opens at once, the verdict comes after.
  function checkFiles() {
    $$('.files[data-av]').forEach((files) => {
      if (files.dataset.avAsked === '1' || !$('.file[data-check=""]', files)) return;
      files.dataset.avAsked = '1';
      fetch(`/message/${files.dataset.av}/checks`, { credentials: 'same-origin' })
        .then((reply) => (reply.ok ? reply.json() : { files: [] }))
        .then((data) => {
          if (!files.isConnected) return;
          (data.files || []).forEach((check) => {
            const tile = $(`.file[data-file="${check.index}"]`, files);
            const note = tile && $('[data-file-note]', tile);
            if (!note) return;
            tile.dataset.check = check.verdict;
            if (check.verdict === 'infected') {
              // An infected file cannot be opened or saved, whatever
              // stood on the tile before.
              note.className = 'file__note file__note--bad';
              note.removeAttribute('title');
              note.textContent = `${files.dataset.avInfected} ${check.name}`;
              tile.classList.add('file--shut');
              $$('.file__open, .file__save, .file__thumb', tile).forEach((part) => part.remove());
            } else if (note.hidden) {
              note.textContent = check.verdict === 'big' ? files.dataset.avBig : files.dataset.avClean;
            } else {
              // The tile already says the main thing ("program"); "no viruses
              // found" does not cancel it.
              return;
            }
            if (note.hidden) {
              note.hidden = false;
              note.before(' · ');
            }
          });
        })
        .catch(() => {});
    });
  }
  document.addEventListener('mailrust:reader', checkFiles);

  // ── Drop-down panels: select and menu ─────────────────────────────────

  const popSelector = '[data-pick], [data-menu]';

  // One panel opened, so the others close. Except those it lies
  // inside: choosing a mailbox in the "new meeting" form closed the
  // form itself, and a meeting from another mailbox could not be created.
  function closePops(except) {
    $$(popSelector).forEach((pop) => {
      if (pop !== except && pop.open && !(except && pop.contains(except))) pop.open = false;
    });
  }

  // A panel by a fixed strip (header, list strip, message and editor
  // tools) must not go past the edge of the screen: there is nothing to scroll
  // it into view. We compute the room under the button; beyond that the panel scrolls itself.
  const FIXED_BARS = '.topbar, .strip, .letter__bar, .editor__tools';

  function fitPop(holder) {
    const panel = $(':scope > .pop', holder);
    if (!panel) return;
    panel.style.removeProperty('--room');
    panel.classList.remove('is-up');
    if (!holder.closest(FIXED_BARS)) return;
    const opener = $(':scope > summary', holder);

    // The button sits at the bottom of the screen (this happens with the reply editor under
    // a message) and the panel is cramped below: we open it upwards if there is
    // more room. The upper bound is the message header, not the window edge.
    if (opener && !panel.classList.contains('pop--up')) {
      const at = opener.getBoundingClientRect();
      const scroll = holder.closest('[data-letter-scroll]');
      const ceiling = scroll ? scroll.getBoundingClientRect().top : 0;
      const below = window.innerHeight - at.bottom - 8;
      const above = at.top - ceiling - 8;
      if (panel.scrollHeight > below && above > below) panel.classList.add('is-up');
    }

    const box = panel.getBoundingClientRect();
    // A panel opened upwards grows from the button towards the top edge.
    const up = opener && box.bottom <= opener.getBoundingClientRect().top + 1;
    const scroll = up && holder.closest('[data-letter-scroll]');
    const ceiling = scroll ? scroll.getBoundingClientRect().top : 0;
    const room = Math.floor(up ? box.bottom - ceiling - 8 : window.innerHeight - box.top - 8);
    if (room >= 160) panel.style.setProperty('--room', `${room}px`);
  }

  document.addEventListener('toggle', (event) => {
    const pop = event.target;
    if (!pop.matches || !pop.matches(popSelector) || !pop.open) return;
    closePops(pop);
    fitPop(pop);
  }, true);

  document.addEventListener('click', (event) => {
    // A click outside an open panel closes it.
    $$(popSelector).forEach((pop) => { if (pop.open && !pop.contains(event.target)) pop.open = false; });

    // A link item inside a menu closes the menu: the navigation may stay
    // in place, and then the menu would remain hanging.
    const link = event.target.closest('.pop a.pop__item');
    if (link) closePops();
  });

  // A click on an already selected item changes nothing, but the panel must
  // close: the person confirmed the choice, not changed their mind.
  document.addEventListener('click', (event) => {
    const option = event.target.closest('[data-pick] .pop__item');
    if (!option) return;
    const radio = $('input[type="radio"]', option);
    const pick = option.closest('[data-pick]');
    if (radio && radio.checked && pick) setTimeout(() => { pick.open = false; }, 0);
  });

  // Select: the label updates, the panel closes, like a native list.
  document.addEventListener('change', (event) => {
    const pick = event.target.closest('[data-pick]');
    if (!pick || event.target.type !== 'radio') return;

    const option = event.target.closest('.pop__item');
    const label = $('[data-pick-label]', pick);
    const text = option && $('[data-pick-text]', option);
    if (label && text) label.textContent = text.textContent.trim();
    pick.open = false;

    // From: both the mailbox and the address go into the form. The mailbox decides which
    // connection the message leaves through, the address what the recipient sees.
    if (pick.matches('[data-from]')) {
      const account = $('[data-from-account-field]', pick);
      const alias = $('[data-from-alias-field]', pick);
      if (account) account.value = event.target.dataset.fromAccount || '';
      if (alias) alias.value = event.target.dataset.fromAlias || '';
      swapSignature(pick.closest('form'), event.target.dataset.fromSignature || '');
    }
  });

  // The sender changed, so does the signature: each mailbox has its own, and
  // a message from one must not go out with another's signature. The signature block in
  // the editor is marked; no block (the person erased it) means we do not impose a signature.
  function swapSignature(form, signature) {
    const block = form && $('[data-editor] [data-signature]', form);
    if (!block) return;

    block.textContent = '';
    const lines = signature.trim() ? ['-- ', ...signature.trim().split('\n')] : [];
    lines.forEach((line, index) => {
      if (index) block.append(document.createElement('br'));
      block.append(line);
    });
    form.dataset.signatureText = block.textContent;
    // The editor changed not from the keyboard, so the draft will not learn about it by itself.
    form.dispatchEvent(new Event('input', { bubbles: true }));
  }

  // ── Date and time ─────────────────────────────────────────────────────
  //
  // Our own calendar instead of the system window: the month as a grid, the time as two
  // numbers. The value lies in a hidden field in the form the server expects,
  // `2026-10-08T15:00`, local time. The markup is `ui.when`.

  const two = (n) => String(n).padStart(2, '0');
  const stamp = (d) => `${d.getFullYear()}-${two(d.getMonth() + 1)}-${two(d.getDate())}T${two(d.getHours())}:${two(d.getMinutes())}`;
  const readStamp = (raw) => {
    const m = /^(\d{4})-(\d\d)-(\d\d)[T ](\d\d):(\d\d)/.exec(raw || '');
    return m ? new Date(+m[1], +m[2] - 1, +m[3], +m[4], +m[5]) : null;
  };
  const sameDay = (a, b) => a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();

  const whenLang = document.documentElement.lang || 'ru';
  const whenMonth = new Intl.DateTimeFormat(whenLang, { month: 'long' });
  const whenWeekday = new Intl.DateTimeFormat(whenLang, { weekday: 'short' });
  const whenShort = new Intl.DateTimeFormat(whenLang, { day: 'numeric', month: 'short' });
  // Which month is open in the panel: each field has its own.
  const whenViews = new WeakMap();

  function whenParts(box) {
    return {
      field: $('[data-when-value]', box),
      label: $('[data-when-label]', box),
      days: $('[data-when-days]', box),
      month: $('[data-when-month]', box),
      hour: $('[data-when-hour]', box),
      minute: $('[data-when-minute]', box),
    };
  }

  // The button label: "Oct 8, 15:00". We remove the dot after the month: the
  // browser puts it there, while the rest of the interface writes months without it.
  function paintWhenLabel(box) {
    const { field, label } = whenParts(box);
    const chosen = readStamp(field.value);
    label.textContent = chosen
      ? `${whenShort.format(chosen).replace('.', '')}, ${two(chosen.getHours())}:${two(chosen.getMinutes())}`
      : label.dataset.empty;
    label.classList.toggle('is-empty', !chosen);
  }

  function paintWhen(box) {
    const parts = whenParts(box);
    const chosen = readStamp(parts.field.value);
    const now = new Date();
    if (!whenViews.has(box)) {
      const base = chosen || now;
      whenViews.set(box, new Date(base.getFullYear(), base.getMonth(), 1));
    }
    const view = whenViews.get(box);

    const name = whenMonth.format(view);
    parts.month.textContent = `${name.charAt(0).toUpperCase()}${name.slice(1)} ${view.getFullYear()}`;
    $$('[data-when-step]', box).forEach((button) => {
      button.setAttribute('aria-label', button.dataset.whenStep === '1' ? words.when_next : words.when_prev);
    });
    parts.hour.setAttribute('aria-label', words.when_hours);
    parts.minute.setAttribute('aria-label', words.when_minutes);

    parts.days.textContent = '';
    // The week starts on Monday; January 1, 2024 is a Monday.
    for (let i = 0; i < 7; i++) {
      const cell = document.createElement('span');
      cell.className = 'when__dow';
      cell.textContent = whenWeekday.format(new Date(2024, 0, 1 + i)).replace('.', '');
      parts.days.append(cell);
    }
    const lead = (view.getDay() + 6) % 7;
    for (let i = 0; i < lead; i++) parts.days.append(document.createElement('span'));

    const future = box.hasAttribute('data-when-future');
    const today = new Date(now.getFullYear(), now.getMonth(), now.getDate());
    const count = new Date(view.getFullYear(), view.getMonth() + 1, 0).getDate();
    for (let day = 1; day <= count; day++) {
      const date = new Date(view.getFullYear(), view.getMonth(), day);
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'when__day';
      button.textContent = day;
      button.dataset.whenDay = day;
      if (sameDay(date, now)) button.classList.add('is-today');
      if (chosen && sameDay(date, chosen)) button.classList.add('is-on');
      if (future && date < today) button.disabled = true;
      parts.days.append(button);
    }

    // Time fields are left alone while they are being typed in.
    if (document.activeElement !== parts.hour) parts.hour.value = chosen ? two(chosen.getHours()) : '';
    if (document.activeElement !== parts.minute) parts.minute.value = chosen ? two(chosen.getMinutes()) : '';
    paintWhenLabel(box);
  }

  // The default hour is nine in the morning; if today is selected and nine
  // has already passed, then the nearest whole hour: "today at 9:00" at three in the afternoon
  // is a time that no longer exists.
  function whenDefaultTime(date) {
    const now = new Date();
    if (sameDay(date, now) && now.getHours() >= 9) return [Math.min(now.getHours() + 1, 23), 0];
    return [9, 0];
  }

  function setWhen(box, date) {
    whenParts(box).field.value = date ? stamp(date) : '';
    paintWhen(box);
  }

  document.addEventListener('toggle', (event) => {
    const box = event.target;
    if (!box.matches || !box.matches('[data-when]') || !box.open) return;
    // We open at the selected month, not where it was scrolled last time.
    whenViews.delete(box);
    paintWhen(box);
  }, true);

  document.addEventListener('click', (event) => {
    const box = event.target.closest('[data-when]');
    if (!box) return;

    const step = event.target.closest('[data-when-step]');
    if (step) {
      const view = whenViews.get(box) || new Date();
      whenViews.set(box, new Date(view.getFullYear(), view.getMonth() + Number(step.dataset.whenStep), 1));
      paintWhen(box);
      return;
    }

    const day = event.target.closest('[data-when-day]');
    if (day) {
      const view = whenViews.get(box);
      const parts = whenParts(box);
      const was = readStamp(parts.field.value);
      const date = new Date(view.getFullYear(), view.getMonth(), Number(day.dataset.whenDay));
      const [hour, minute] = was ? [was.getHours(), was.getMinutes()] : whenDefaultTime(date);
      date.setHours(hour, minute);
      setWhen(box, date);
      return;
    }

    if (event.target.closest('[data-when-clear]')) {
      setWhen(box, null);
      box.open = false;
      whenParts(box).field.dispatchEvent(new Event('change', { bubbles: true }));
      return;
    }

    if (event.target.closest('[data-when-done]')) {
      const { field } = whenParts(box);
      // Required and empty: the panel stays; closing it would mean
      // pretending a time was chosen.
      if (!field.value && box.hasAttribute('data-when-required')) return;
      box.open = false;
      field.dispatchEvent(new Event('change', { bubbles: true }));
    }
  });

  // Time is typed as digits. Extra characters are dropped at once, the limits are fixed
  // when the field is left: a "7" in the middle of typing "17" must not be touched.
  document.addEventListener('input', (event) => {
    if (!event.target.matches('[data-when-hour], [data-when-minute]')) return;
    event.target.value = event.target.value.replace(/\D/g, '').slice(0, 2);
    const box = event.target.closest('[data-when]');
    const parts = whenParts(box);
    const hour = Math.min(Number(parts.hour.value || 0), 23);
    const minute = Math.min(Number(parts.minute.value || 0), 59);
    // A time without a day refers to today.
    const date = readStamp(parts.field.value) || new Date();
    date.setHours(hour, minute);
    parts.field.value = stamp(date);
    paintWhen(box);
  });

  document.addEventListener('focusout', (event) => {
    if (!event.target.matches('[data-when-hour], [data-when-minute]')) return;
    const box = event.target.closest('[data-when]');
    if (box) setTimeout(() => paintWhen(box), 0);
  });

  // Enter in a time field is the same as "done", not submitting the whole form.
  document.addEventListener('keydown', (event) => {
    if (event.key !== 'Enter' || !event.target.matches('[data-when-hour], [data-when-minute]')) return;
    event.preventDefault();
    const done = $('[data-when-done]', event.target.closest('[data-when]'));
    if (done) done.click();
  });

  // A form with a required and empty time is not submitted: we open
  // the field. But only when the button that time belongs to was pressed:
  // a field in a panel ("send later") is checked only by the buttons of the same
  // panel. The plain "Send" and "delete draft" stand outside, and
  // an empty time does not get in their way.
  document.addEventListener('submit', (event) => {
    const button = event.submitter;
    if (!button) return;
    const empty = $$('[data-when][data-when-required]', event.target).find((box) => {
      const field = $('[data-when-value]', box);
      if (!field.name || field.value) return false;
      const panel = box.parentElement.closest('.pop');
      return panel ? panel.contains(button) : true;
    });
    if (!empty) return;
    event.preventDefault();
    event.stopImmediatePropagation();
    empty.open = true;
  }, true);

  const paintWhenLabels = () => $$('[data-when]').forEach(paintWhenLabel);
  document.addEventListener('mailrust:reader', paintWhenLabels);
  paintWhenLabels();

  // An action's detail. A menu button carries its own (snooze time, label
  // number), while the form is one for the whole strip: before submitting, the detail
  // is moved into its hidden field.
  document.addEventListener('click', (event) => {
    const button = event.target.closest('[data-detail-value]');
    if (!button) return;
    const form = document.getElementById(button.dataset.detailForm || 'bulk');
    const field = form && $('[data-detail]', form);
    if (field) field.value = button.dataset.detailValue;
  }, true);

  // A custom snooze time: the field lies in the same menu and submits the same
  // form, only with an exact date.
  document.addEventListener('change', (event) => {
    const field = event.target.closest('[data-snooze-at]');
    if (!field || !field.value) return;
    const form = document.getElementById(field.dataset.detailForm || 'bulk');
    const detail = form && $('[data-detail]', form);
    if (!detail) return;
    detail.value = 'at:' + field.value;
    submitAction(form, 'snooze');
  });

  function submitAction(form, action) {
    const hidden = document.createElement('input');
    hidden.type = 'hidden';
    hidden.name = 'action';
    hidden.value = action;
    form.appendChild(hidden);
    form.requestSubmit();
    hidden.remove();
  }

  // ── Small things shared by all screens ────────────────────────────────

  // File picker: we show what was chosen.
  document.addEventListener('change', (event) => {
    const holder = event.target.closest('[data-file]');
    if (!holder || event.target.type !== 'file') return;
    const names = Array.from(event.target.files).map((f) => f.name);
    const out = $('[data-file-name]', holder);
    if (out) out.textContent = names.length > 1
      ? (words.files_chosen || '{n}').replace('{n}', names.length)
      : (names[0] || '');
  });

  // Keyboard help also opens with a button in the status bar.
  document.addEventListener('click', (event) => {
    if (!event.target.closest('[data-keys-open]')) return;
    const keys = $('[data-keys]');
    if (keys && keys.showModal && !keys.open) keys.showModal();
  });

  // Navigation on a narrow screen: the panel slides in on top and closes with everything
  // that can close it: the shade, Esc and choosing an item.
  document.addEventListener('click', (event) => {
    if (!app) return;
    if (event.target.closest('[data-nav]')) app.classList.toggle('is-nav');
    else if (event.target.closest('[data-scrim]') || event.target.closest('[data-rail] a')) app.classList.remove('is-nav');
  });

  // Signing out also erases what was saved for offline work: on a shared
  // machine the next person must not get someone else's mail from the cache.
  document.addEventListener('submit', (event) => {
    if (!event.target.matches('[data-logout]')) return;
    if (navigator.serviceWorker && navigator.serviceWorker.controller) {
      navigator.serviceWorker.controller.postMessage('mailrust-forget');
    }
  });

  // ── Toasts ────────────────────────────────────────────────────────────
  //
  // The result of an action and "undo". The server draws the toasts: they come already in
  // the markup, in the stack, and the "undo" button in them is a plain form. The script
  // only counts down each one's lifetime, removes the expired ones and can put
  // its own toast in the same stack.

  // An expired toast must not come back on a page reload, so
  // we remove its trace from the address. `NOTES` is everything the server uses to report the result
  // of an action; these words do not get into the browser history.
  const NOTES = ['undo', 'undone', 'queued', 'late', 'sent', 'fail', 'unsub', 'rsvp', 'added', 'failed', 'saved',
    'many', 'muted', 'applied', 'lone', 'told', 'task', 'feed'];

  function cleanUrl(raw) {
    const url = new URL(raw, location.href);
    NOTES.forEach((key) => url.searchParams.delete(key));
    return url.pathname + url.search + url.hash;
  }

  if (cleanUrl(location.href) !== location.pathname + location.search + location.hash) {
    history.replaceState(history.state, '', cleanUrl(location.href));
  }

  const toastStack = $('[data-toast-stack]');
  // Toasts whose lifetime is running now: for each, how to stop and resume it.
  const toastClocks = new Map();

  function dropToast(toast) {
    if (!toast || !toast.isConnected || toast.classList.contains('is-leaving')) return;
    toastClocks.delete(toast);
    toast.classList.add('is-leaving');
    // With a margin over the leaving duration, as with the message panel.
    setTimeout(() => toast.remove(), 260);
  }

  function armToast(toast) {
    // "mailrust was updated": the server keeps the note until the page says it was
    // shown, so a load nobody saw (the first one in a new browser reloads at once)
    // does not use it up.
    if (toast.hasAttribute('data-news')) {
      fetch('/news/seen', { method: 'POST', credentials: 'same-origin', keepalive: true }).catch(() => {});
    }
    const seconds = parseFloat(toast.dataset.life);
    // Zero means a toast without a lifetime: an error waits to be closed.
    if (!(seconds > 0)) return;

    toast.style.setProperty('--life', seconds + 's');
    toast.classList.add('is-live');

    let left = seconds * 1000;
    let since = Date.now();
    let timer = setTimeout(() => dropToast(toast), left);

    // Undo send: the lifetime is real, the message leaves by it whether anyone looks at
    // the toast or not. We do not stop it, but we count it down in digits.
    const count = $('[data-undo-left]', toast);
    if (count) {
      const deadline = since + left;
      const tick = setInterval(() => {
        if (!toast.isConnected) { clearInterval(tick); return; }
        count.textContent = Math.max(0, Math.ceil((deadline - Date.now()) / 1000));
      }, 250);
      return;
    }

    // Other toasts need a lifetime only so they do not hang forever. While the
    // toast is being looked at (the cursor over it, focus in it), or while the tab is
    // hidden, it stands still: "undo" must not vanish from under the hand.
    const busy = () => document.hidden || toast.matches(':hover') || toast.contains(document.activeElement);
    const hold = () => {
      if (timer === null) return;
      clearTimeout(timer);
      timer = null;
      left -= Date.now() - since;
      toast.classList.add('is-held');
    };
    const go = () => {
      if (timer !== null || busy()) return;
      since = Date.now();
      timer = setTimeout(() => dropToast(toast), Math.max(left, 0));
      toast.classList.remove('is-held');
    };

    toast.addEventListener('mouseenter', hold);
    toast.addEventListener('mouseleave', go);
    toast.addEventListener('focusin', hold);
    // Focus moves with a delay: we ask where it is afterwards.
    toast.addEventListener('focusout', () => setTimeout(go, 0));
    toastClocks.set(toast, { hold, go });
    if (busy()) hold();
  }

  document.addEventListener('visibilitychange', () => {
    toastClocks.forEach((clock) => (document.hidden ? clock.hold() : clock.go()));
  });

  const iconMarkup = (name, cls = '') =>
    `<svg class="icon${cls ? ' ' + cls : ''}" viewBox="0 0 16 16" aria-hidden="true"><use href="#i-${name}"/></svg>`;

  // A toast from the script: the same brick the server draws (`ui.toast`).
  // `act` is the word on the button; the button itself only closes the toast: the
  // script has no action that could be undone on the server.
  function showToast({ text, icon = 'check', tone = '', life = 6, act = '', onAct = null }) {
    if (!toastStack) return null;

    const toast = document.createElement('div');
    toast.className = 'toast' + (tone ? ' toast--' + tone : '');
    toast.setAttribute('role', tone === 'bad' ? 'alert' : 'status');
    toast.dataset.toast = '';
    toast.dataset.life = life;
    toast.innerHTML = iconMarkup(icon, 'toast__icon')
      + '<span class="toast__text"></span>'
      + (act ? `<button class="btn btn--sm btn--soft toast__act" type="button" data-toast-close>${iconMarkup('undo')}<span></span></button>` : '')
      + `<button class="btn btn--icon btn--sm toast__close" type="button" data-toast-close>${iconMarkup('close')}</button>`
      + '<span class="toast__bar" aria-hidden="true"></span>';
    // Words only as text: something foreign (a server answer) can get into the toast.
    $('.toast__text', toast).textContent = text;
    if (act) $('.toast__act > span', toast).textContent = act;
    $('.toast__close', toast).setAttribute('aria-label', words.toast_close || '');

    // The toast button may have its own job: bringing back what the script
    // replaced. It closes the toast in any case.
    if (act && onAct) $('.toast__act', toast).addEventListener('click', onAct);

    toastStack.append(toast);
    armToast(toast);
    return toast;
  }

  document.addEventListener('click', (event) => {
    const close = event.target.closest('[data-toast-close]');
    if (close) dropToast(close.closest('.toast'));
  });

  $$('.toast', toastStack || document.createElement('div')).forEach(armToast);

  // ── Look: theme, density, toasts ──────────────────────────────────────

  // A trial toast: the person chose a place, a look or a lifetime and immediately sees
  // what exactly they chose. Just one: the next trial replaces the previous.
  let demoToast = null;

  // Binding is a function: the settings screen also arrives without a page
  // reload, and its switchers are new every time.
  const bindLooks = () => $$('[data-look]').forEach((group) => {
    const attr = group.dataset.look;               // theme | density | corner…
    const name = 'mailrust_' + attr;
    // The chosen value in words, where the switcher itself carries no words. The label
    // is named after its switcher: looking for it "somewhere nearby" will not do:
    // the others stand nearby too, and the place label would label the toast look.
    const label = $(`[data-look-label="${attr}"]`);
    const paint = () => $$('[data-value]', group).forEach((button) => {
      const on = button.dataset.value === root.dataset[attr];
      button.classList.toggle('is-on', on);
      button.setAttribute('aria-pressed', on ? 'true' : 'false');
      if (on && label) label.textContent = button.getAttribute('aria-label') || button.textContent.trim();
    });

    group.addEventListener('click', (event) => {
      const button = event.target.closest('[data-value]');
      if (!button) return;
      root.dataset[attr] = button.dataset.value;
      cookie.set(name, button.dataset.value);
      paint();

      if (!group.hasAttribute('data-demo')) return;
      if (demoToast) demoToast.remove();
      demoToast = showToast({
        text: words.toast_demo,
        act: words.undo_action,
        life: Number(root.dataset.grace) || 10,
      });
    });
    paint();
  });

  // The same for a select: swipe gestures on a message row. We listen on the
  // document: the settings screen also arrives without a reload.
  document.addEventListener('change', (event) => {
    const holder = event.target.closest && event.target.closest('[data-look-pick]');
    if (!holder || event.target.type !== 'radio') return;
    const attr = holder.dataset.lookPick;
    root.dataset[attr] = event.target.value;
    cookie.set('mailrust_' + attr, event.target.value);
  });

  // ── Install and notifications ─────────────────────────────────────────
  //
  // The service worker is always installed, while notification permission
  // is asked for only by a button in the settings: an unsolicited permission request
  // is declined without looking, and it cannot be asked a second time.

  function pushBytes(base64) {
    const padded = (base64 + '='.repeat((4 - base64.length % 4) % 4)).replace(/-/g, '+').replace(/_/g, '/');
    const binary = atob(padded);
    const out = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) out[i] = binary.charCodeAt(i);
    return out;
  }

  function pushSend(subscription) {
    const raw = subscription.toJSON();
    if (!raw.keys) return;
    const body = new URLSearchParams({ endpoint: raw.endpoint, p256dh: raw.keys.p256dh, auth: raw.keys.auth });
    fetch('/push/subscribe', { method: 'POST', credentials: 'same-origin', body }).catch(() => {});
  }

  function pushSubscribe(registration) {
    registration.pushManager.getSubscription().then((existing) => {
      if (existing) return pushSend(existing);
      return fetch('/push/key', { credentials: 'same-origin' })
        .then((r) => (r.ok ? r.text() : null))
        .then((key) => key && registration.pushManager
          .subscribe({ userVisibleOnly: true, applicationServerKey: pushBytes(key) })
          .then(pushSend));
    }).catch(() => {});
  }

  if ('serviceWorker' in navigator) {
    navigator.serviceWorker.register('/sw.js').then((registration) => {
      // Permission is already there, so there should be a subscription. It could have disappeared:
      // the browser renewed the push address or the person cleared their data.
      if ('PushManager' in window && 'Notification' in window && Notification.permission === 'granted' && app) {
        pushSubscribe(registration);
      }
    }).catch(() => {});
  }

  const bindNotify = () => {
    const button = $('[data-notify-ask]');
    const state = $('[data-notify-state]');
    if (!button) return;

    const paint = () => {
      if (!('Notification' in window)) { button.hidden = true; return; }
      const now = Notification.permission;
      if (state) state.textContent = now === 'granted' ? words.notify_on : now === 'denied' ? words.notify_off : '';
      button.hidden = now !== 'default';
    };

    button.addEventListener('click', () => {
      // Permission and subscription are one action: permission without a subscription
      // gives nothing, notifications will not come anyway.
      Notification.requestPermission().then((verdict) => {
        paint();
        if (verdict === 'granted' && navigator.serviceWorker) navigator.serviceWorker.ready.then(pushSubscribe);
      });
    });
    paint();
  };

  // ── Passkeys ──────────────────────────────────────────────────────────
  //
  // Only the script can talk to the device ("touch the sensor"): the server
  // gives a challenge, the device signs it, and the answer goes as a plain form:
  // a passkey sign-in ends with the same redirect as a password sign-in.

  const keysWork = !!(window.PublicKeyCredential && navigator.credentials && navigator.credentials.create && navigator.credentials.get);
  const KEY_FORMS = 'form[data-passkey-add], form[data-passkey-login]';
  const keyText = (buffer) => btoa(String.fromCharCode(...new Uint8Array(buffer)))
    .replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
  const keyUrl = (form) => (form.matches('[data-passkey-add]') ? '/settings/passkey/start' : '/login/passkey/start');

  // We take the challenge in advance, as soon as the person reaches for the button: some
  // browsers only allow calling the device straight from a press, without
  // waiting for the server between the press and the device window. A challenge lives five
  // minutes; we keep it for four.
  const keyCalls = new Map();
  function keyCall(url) {
    const held = keyCalls.get(url);
    if (held && Date.now() - held.at < 240000) return held.wait;
    const wait = fetch(url, { method: 'POST', credentials: 'same-origin', headers: { Accept: 'application/json' } })
      .then((r) => (r.ok ? r.json() : Promise.reject(new Error('start'))));
    keyCalls.set(url, { at: Date.now(), wait });
    wait.catch(() => keyCalls.delete(url));
    return wait;
  }

  const warmKey = (event) => {
    const form = keysWork && event.target.closest && event.target.closest(KEY_FORMS);
    if (form) keyCall(keyUrl(form)).catch(() => {});
  };
  document.addEventListener('pointerover', warmKey, { passive: true });
  document.addEventListener('focusin', warmKey);

  // What to tell the device: create a key for this person...
  const keyMake = (start) => navigator.credentials.create({ publicKey: {
    challenge: pushBytes(start.challenge),
    rp: start.rp,
    user: { id: pushBytes(start.user.id), name: start.user.name, displayName: start.user.displayName },
    pubKeyCredParams: start.kinds.map((alg) => ({ type: 'public-key', alg })),
    // The key lives in the device itself and names the person itself; otherwise
    // the sign-in page would have to ask for the name first. And the device
    // must recognise the person: fingerprint, face or PIN.
    authenticatorSelection: { residentKey: 'required', requireResidentKey: true, userVerification: 'required' },
    excludeCredentials: start.exclude.map((id) => ({ type: 'public-key', id: pushBytes(id) })),
    attestation: 'none',
    timeout: 120000,
  } });
  // ...or sign the challenge with the key it has for us.
  const keyAsk = (start) => navigator.credentials.get({ publicKey: {
    challenge: pushBytes(start.challenge),
    rpId: start.rp_id,
    userVerification: 'required',
    timeout: 120000,
  } });

  document.addEventListener('submit', (event) => {
    const form = event.target.closest && event.target.closest(KEY_FORMS);
    if (!form) return;
    // The form is not submitted by itself but after the device answers; the shared
    // form interception does not reach it.
    event.preventDefault();
    event.stopPropagation();
    if (!keysWork || form.dataset.busy) return;

    const adding = form.matches('[data-passkey-add]');
    const url = keyUrl(form);
    const put = (name, value) => { if (form.elements[name]) form.elements[name].value = value; };
    form.dataset.busy = '1';

    keyCall(url)
      .then((start) => {
        // A challenge works once: the next attempt takes a new one.
        keyCalls.delete(url);
        put('token', start.token);
        return adding ? keyMake(start) : keyAsk(start);
      })
      .then((made) => {
        const answer = made.response;
        put('cred', keyText(made.rawId));
        put('client', keyText(answer.clientDataJSON));
        if (adding) {
          const key = answer.getPublicKey && answer.getPublicKey();
          if (!key || !answer.getAuthenticatorData) throw new Error('old');
          put('device', keyText(answer.getAuthenticatorData()));
          put('key', keyText(key));
          put('alg', answer.getPublicKeyAlgorithm());
        } else {
          put('device', keyText(answer.authenticatorData));
          put('signature', keyText(answer.signature));
          put('handle', answer.userHandle ? keyText(answer.userHandle) : '');
        }
        form.submit();
      })
      .catch((error) => {
        delete form.dataset.busy;
        const name = (error && error.name) || '';
        // The person closed the device window themselves: nothing to say.
        if (name === 'NotAllowedError' || name === 'AbortError') return;
        // The device recognised itself in the list of already added ones.
        const text = name === 'InvalidStateError' ? words.told_passkey_known : words.passkey_failed;
        showToast({ text, icon: 'alert', tone: 'bad', life: 0 });
      });
  }, true);

  // Passkey buttons are shown only where they will work.
  const bindKeys = () => {
    $$(KEY_FORMS).forEach((form) => { form.hidden = !keysWork; });
    $$('[data-passkey-none]').forEach((note) => { note.hidden = keysWork; });
    // On the sign-in page we take the challenge at once: on a phone a tenth of a second
    // passes between the touch and the press, and the server answer might not
    // make it. It costs the server nothing: it does not store issued challenges.
    const login = keysWork && $('form[data-passkey-login]');
    if (login) keyCall(keyUrl(login)).catch(() => {});
  };

  // ═══ Mail ═════════════════════════════════════════════════════════════

  // Whether we are on the mail screen now. We ask every time rather than remembering
  // at load: screens replace each other without a page reload, and
  // a remembered "we are in settings" would outlive the settings themselves.
  const onMail = () => !!$('[data-mail]');

  // A prefetch request: the page asks for a message or a section while the person
  // has only moved the cursor over it. By this header the server knows it has not
  // been shown yet, and does not mark the message as read.
  const PEEK = { 'X-Mailrust-Peek': '1' };

  // ── Opening a message without a page reload ───────────────────────────
  //
  // The list, panel and header do not change when a message opens; reloading
  // them for one panel means paying for an extra round trip to the server. Here
  // only a piece of the message markup is fetched. And so as not to wait for even that,
  // the message starts loading in advance, when the cursor lingers on the
  // row: by the time of the click the answer is already in hand.

  const cache = new Map();

  function partial(href) {
    return href + (href.includes('?') ? '&' : '?') + 'partial=reader';
  }

  function prefetch(href) {
    if (cache.has(href)) return cache.get(href);
    const promise = fetch(partial(href), { credentials: 'same-origin', headers: PEEK })
      .then((r) => (r.ok ? r.text() : null))
      .catch(() => null);
    cache.set(href, promise);
    // The message might change (flag, label), so we keep the answer briefly.
    setTimeout(() => { if (cache.get(href) === promise) cache.delete(href); }, 20000);
    return promise;
  }

  // The message is shown: now it is read. We tell the server ourselves:
  // the message request went in advance and marked nothing.
  let seenLetter = '';

  function markSeen(id) {
    if (!id || id === seenLetter) return;
    seenLetter = id;
    const row = $(`.row[data-row="${id}"]`);
    const fresh = !!row && row.classList.contains('is-unread');
    fetch(`/message/${id}/seen`, { method: 'POST', credentials: 'same-origin', keepalive: true })
      // The message was new: the counters in the panel and the header are now one
      // less; we take them from the server rather than counting ourselves.
      .then(() => { if (fresh) refreshList(); })
      .catch(() => {});
    if (row) row.classList.remove('is-unread');
  }

  // The message now in the panel is shown. So are the messages of its
  // conversation that came expanded because they were new: they too are
  // in view. We report them quietly: their list row is shared with
  // the panel's message.
  function seeOpenLetter() {
    const open = reader();
    if (!open || open.dataset.kind !== 'letter') { seenLetter = ''; return; }
    markSeen(open.dataset.message);
    $$('[data-talk-item][data-fresh]', open).forEach((item) => {
      item.removeAttribute('data-fresh');
      if (item.dataset.talkItem === open.dataset.message) return;
      fetch(`/message/${item.dataset.talkItem}/seen`, { method: 'POST', credentials: 'same-origin', keepalive: true })
        .catch(() => {});
    });
  }

  // Exactly the message panel, not "the first thing with data-reader": the same
  // attribute is on the page root (the panel width), and a query without narrowing
  // found it. The message then replaced THE WHOLE PAGE.
  const READER = '.reader[data-reader]';
  function reader() { return $(READER); }

  function paintReader(html, href, push = true) {
    const holder = document.createElement('div');
    holder.innerHTML = html;
    const fresh = $(READER, holder);
    const old = reader();

    if (!fresh) return closeReader(href, push);
    // Something else is about to take the editor's place: we save it first.
    flushDraft();

    if (old) {
      // A message replaces a message: the panel stays, the content changes.
      old.replaceWith(fresh);
    } else {
      fresh.classList.add('is-entering');
      app.appendChild(fresh);
      requestAnimationFrame(() => requestAnimationFrame(() => fresh.classList.remove('is-entering')));
    }
    app.classList.add('is-reading');

    // First "shown", then "opened": the first checks whether the message was
    // new, and the second removes that mark from the row.
    seeOpenLetter();
    markOpen(fresh.dataset.message);
    if (push) pushUrl(href);
    afterReader();
  }

  function closeReader(href, push = true) {
    const old = reader();
    flushDraft();
    if (old) {
      // The message slides away and only then is removed from the markup;
      // otherwise it would vanish with a jerk.
      old.classList.add('is-leaving');
      // With a margin over the slide duration: removing earlier would cut
      // the motion off on its last frame.
      setTimeout(() => old.remove(), 260);
    }
    app.classList.remove('is-reading');
    markOpen(null);
    seenLetter = '';
    if (push && href) pushUrl(href);
  }

  function markOpen(id) {
    $$('.row.is-open').forEach((row) => row.classList.remove('is-open'));
    if (!id) return;
    const row = $(`.row[data-row="${id}"]`);
    if (!row) return;
    row.classList.add('is-open');
    // An opened message is no longer unread; the server does the same.
    row.classList.remove('is-unread');
  }

  function openHref(href, push = true) {
    return prefetch(href).then((html) => {
      if (html === null) { location.href = href; return; }
      paintReader(html, href, push);
    });
  }

  // ── Reply under the message ───────────────────────────────────────────
  //
  // A reply or forward is written under the message being replied to: it
  // stays in view. If the message is already in the panel, there is no point
  // redrawing it for the form under it: only the editor arrives and takes its
  // allotted place.

  // The panel with the message this address offers to reply to, if
  // that message is in it right now.
  function replyTarget(href) {
    const url = new URL(href, location.href);
    const mode = url.searchParams.get('compose');
    const open = reader();
    if (!open || open.dataset.kind !== 'letter' || !['reply', 'reply-all', 'forward', 'forward-raw'].includes(mode)) return null;
    return url.searchParams.get('id') === open.dataset.message ? open : null;
  }

  function openReply(href, push = true) {
    const open = replyTarget(href);
    if (!open) return openHref(href, push);
    flushDraft();
    return fetch(href + '&partial=composer', { credentials: 'same-origin' })
      .then((r) => (r.ok ? r.text() : null))
      .catch(() => null)
      .then((html) => {
        const holder = document.createElement('div');
        holder.innerHTML = html || '';
        const form = $('[data-composer]', holder);
        const slot = open.isConnected && $('[data-reply-slot]', open);
        // Something else came, or the panel is already different: we open the usual way.
        if (!form || !slot || !form.hasAttribute('data-inline')) return openHref(href, push);
        slot.replaceChildren(form);
        const buttons = $('[data-reply-buttons]', open);
        if (buttons) buttons.hidden = true;
        if (push) pushUrl(href);
        afterReader();
        form.scrollIntoView({ block: 'nearest' });
      });
  }

  // Removes the editor from under the message; what was typed is already in drafts.
  // `href` is where to return in history (the message's own address).
  function closeReply(href, push = true) {
    const open = reader();
    const form = open && $('[data-reply-slot] [data-composer]', open);
    if (!form) return false;
    flushDraft();
    const back = href || ($('[data-close-reply]', form) || { getAttribute() { return ''; } }).getAttribute('href');
    form.remove();
    boundComposer = null;
    const buttons = $('[data-reply-buttons]', open);
    if (buttons) buttons.hidden = false;
    if (push && back) pushUrl(back);
    return true;
  }

  // Whatever leads into the panel (a message, a reply, the editor) comes here: what
  // is already on screen is not drawn a second time.
  function showPanel(href, push = true) {
    if (replyTarget(href)) return openReply(href, push);

    // From a reply back to the same message: we remove the editor, the message stays.
    const url = new URL(href, location.href);
    const open = reader();
    if (open && open.dataset.kind === 'letter' && !url.searchParams.get('compose')
        && url.searchParams.get('id') === open.dataset.message
        && !url.searchParams.get('images') && !url.searchParams.get('plain')
        && $('[data-reply-slot] [data-composer]', open)) {
      closeReply(href, push);
      return Promise.resolve();
    }
    return openHref(href, push);
  }

  if (app) {
    document.addEventListener('click', (event) => {
      // Service clicks (new tab, middle button) are left alone.
      if (event.metaKey || event.ctrlKey || event.shiftKey || event.button !== 0) return;
      // From another screen the message and editor open together with the
      // mail itself: the general navigation handles that, see "Navigation".
      if (!onMail()) return;

      const link = event.target.closest('[data-row-link]');
      if (link) {
        event.preventDefault();
        showPanel(link.getAttribute('href'));
        return;
      }

      const compose = event.target.closest('[data-compose]');
      if (compose) {
        event.preventDefault();
        openHref(compose.getAttribute('href'));
        return;
      }

      // The reply's cross returns to the message, the message's cross to the list.
      const back = event.target.closest('[data-close-reply]');
      if (back) {
        event.preventDefault();
        closeReply(back.getAttribute('href'));
        return;
      }

      const close = event.target.closest('[data-close]');
      if (close) {
        event.preventDefault();
        closeReader(close.getAttribute('href'));
      }
    });
  }

  // ── Conversation thread ───────────────────────────────────────────────
  //
  // The messages of a conversation stand in a row; a collapsed one is a line. Expanding means
  // asking the server for its card: until the click the message was not read from disk.
  // Once expanded, it collapses and expands in place.

  function openTalk(item) {
    const row = $('[data-talk-open]', item);
    if ($('.talk__body', item)) {
      item.classList.add('is-open');
      if (row) row.setAttribute('aria-expanded', 'true');
      fitFrames();
      return;
    }
    if (item.dataset.loading) return;
    item.dataset.loading = '1';
    const list = (app && app.dataset.here) || '/mail';
    const url = `${list}${list.includes('?') ? '&' : '?'}id=${encodeURIComponent(item.dataset.talkItem)}&partial=card`;
    // Without the prefetch mark: the message was expanded, so it was shown, and the server
    // marks it as read itself.
    fetch(url, { credentials: 'same-origin' })
      .then((r) => (r.ok ? r.text() : null))
      .catch(() => null)
      .then((html) => {
        delete item.dataset.loading;
        if (!item.isConnected) return;
        // It did not open, so we say so: a row silently left collapsed
        // looks like "I pressed and it does not work".
        if (!html) { showToast({ text: words.talk_failed, icon: 'alert', tone: 'bad', life: 8 }); return; }
        const holder = document.createElement('ol');
        holder.innerHTML = html;
        const fresh = $('[data-talk-item]', holder);
        if (!fresh) return;
        const wasNew = item.classList.contains('is-unread');
        item.replaceWith(fresh);
        fitFrames();
        document.dispatchEvent(new CustomEvent('mailrust:reader'));
        // The message was new: the numbers in the panel and the list row are stale.
        if (wasNew) refreshList();
      });
  }

  document.addEventListener('click', (event) => {
    if (!event.target.closest) return;

    // The "N more messages" stack expands the hidden rows and goes away.
    const stack = event.target.closest('[data-talk-unstack]');
    if (stack) {
      const holder = stack.closest('[data-talk-stack]');
      $$('[data-talk-tucked]', holder.parentElement).forEach((item) => {
        item.hidden = false;
        item.removeAttribute('data-talk-tucked');
      });
      holder.remove();
      return;
    }

    const row = event.target.closest('[data-talk-open]');
    if (row) { openTalk(row.closest('[data-talk-item]')); return; }

    // The header of an expanded message collapses it, if the click was on the header
    // itself, not on a button or link in it, and no text was being selected in it.
    const head = event.target.closest('[data-talk-fold]');
    if (head && !event.target.closest('a, button, summary, input') && String(window.getSelection()) === '') {
      const item = head.closest('[data-talk-item]');
      item.classList.remove('is-open');
      const opener = $('[data-talk-open]', item);
      if (opener) opener.setAttribute('aria-expanded', 'false');
    }
  });

  // A collapsed quote in a reply: show it to someone replying inline.
  document.addEventListener('click', (event) => {
    const button = event.target.closest && event.target.closest('[data-quote-toggle]');
    if (!button) return;
    const editor = button.closest('.editor');
    const folded = editor.classList.toggle('is-quote-folded');
    button.setAttribute('aria-expanded', folded ? 'false' : 'true');
  });

  // ── Message on the side or full width ─────────────────────────────────
  //
  // Going through mail, people keep the message on the side next to the list; reading a long one,
  // they expand it. The choice is remembered: it is a habit, not a one-off decision.

  // The choice used to live in browser storage, and an expanded panel was first
  // drawn narrow on every load. Now it travels as a cookie, and the server sets the right
  // size; the old choice is moved over once.
  if (!cookie.get('mailrust_reader')) {
    let old = '';
    try { old = localStorage.getItem('mailrust-reader-mode') || ''; } catch (e) { old = ''; }
    if (old === 'wide') {
      cookie.set('mailrust_reader', 'wide');
      root.dataset.reader = 'wide';
    }
  }

  function applyReaderMode() {
    const wide = root.dataset.reader === 'wide';

    $$('[data-reader-mode]').forEach((button) => {
      const label = wide ? words.reader_collapse : words.reader_expand;
      button.dataset.tip = label;
      button.setAttribute('aria-label', label);
      const use = $('use', button);
      if (use) use.setAttribute('href', wide ? '#i-collapse' : '#i-expand');
    });
  }

  document.addEventListener('click', (event) => {
    if (!event.target.closest('[data-reader-mode]')) return;
    const next = root.dataset.reader === 'wide' ? 'side' : 'wide';
    root.dataset.reader = next;
    cookie.set('mailrust_reader', next);
    applyReaderMode();
  });

  // Everything to do with a freshly inserted panel.
  function afterReader(focus = true) {
    applyReaderMode();
    bindEditor();
    fitFrames();
    document.dispatchEvent(new CustomEvent('mailrust:reader'));
    if (!focus) return;
    const panel = reader();
    const first = panel && $('[autofocus]', panel);
    if (!first) return;
    first.focus();
    if (first.matches('[data-editor]')) caretToOwn(first);
  }

  // The caret in the editor goes to the end of what the person wrote themselves: in a reply
  // that is the empty first line above the signature and quote, in a draft the end
  // of its text. The browser would put it at the start, which in a draft is
  // before what is already written.
  function caretToOwn(editor) {
    const own = ownNodes(editor).filter((node) => node.nodeType === 1);
    const last = own[own.length - 1];
    if (!last) return;
    const range = document.createRange();
    // An empty line is held by a <br>; the caret goes before it, otherwise the first
    // letter would land on the second line.
    const tail = last.lastChild;
    if (tail && tail.nodeName === 'BR') range.setStartBefore(tail);
    else { range.selectNodeContents(last); range.collapse(false); }
    range.collapse(true);
    const selection = window.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
  }

  // ── A laid-out message in its own frame ───────────────────────────────
  //
  // A frame without permissions cannot report its height, but we can
  // measure it ourselves: scripts inside are forbidden, and measuring is safe. The message
  // gets exactly as much height as it takes: the panel scrolls, not a
  // window inside a window.

  function fitFrame(frame) {
    const doc = frame.contentDocument;
    const page = doc && doc.documentElement;
    if (!page || !doc.body) return;

    // Newsletters are laid out for their own width, often wider than the panel. Scrolling
    // a message sideways is torture, so a too-wide one is scaled down as a whole,
    // as mail on a phone does. We scale with a transform, not by
    // recomputing the layout: measurements under it stay at natural size
    // and do not depend on the previous pass.
    const body = doc.body;
    page.style.overflow = 'hidden';
    body.style.transform = '';
    body.style.width = '';

    const room = frame.clientWidth;
    const need = Math.max(page.scrollWidth, body.scrollWidth);
    let scale = 1;
    if (room > 0 && need > room + 1) {
      scale = room / need;
      body.style.width = need + 'px';
      body.style.transformOrigin = '0 0';
      body.style.transform = `scale(${scale})`;
    }

    // The height fits the message exactly: the panel scrolls, not a window inside a window.
    // We reset it before measuring, otherwise the frame could not get shorter than before.
    frame.style.height = '0px';
    const natural = Math.max(body.scrollHeight, body.offsetHeight);
    frame.style.height = Math.ceil(natural * scale) + 'px';
  }

  function watchFrame(frame) {
    if (frame.dataset.watched) return;
    frame.dataset.watched = '1';

    const settle = () => {
      const doc = frame.contentDocument;
      if (!doc || !doc.body) return;
      fitFrame(frame);
      // Images arrive later and push the message apart.
      $$('img', doc).forEach((img) => {
        if (!img.complete) img.addEventListener('load', () => fitFrame(frame), { once: true });
      });
    };

    frame.addEventListener('load', settle);
    // The frame could have loaded before we attached the listener.
    if (frame.contentDocument && frame.contentDocument.readyState === 'complete') settle();
  }

  function fitFrames() {
    $$('[data-letter-frame]').forEach(watchFrame);
  }

  // The message panel changes width (expanding, the browser window), so the message
  // is fitted again.
  const frameWidths = new WeakMap();
  if (window.ResizeObserver) {
    const observer = new ResizeObserver((entries) => {
      entries.forEach((entry) => {
        const frame = entry.target;
        const width = Math.round(entry.contentRect.width);
        if (frameWidths.get(frame) === width) return;
        frameWidths.set(frame, width);
        fitFrame(frame);
      });
    });
    const adopt = () => $$('[data-letter-frame]').forEach((frame) => {
      if (!frameWidths.has(frame)) { frameWidths.set(frame, -1); observer.observe(frame); }
    });
    document.addEventListener('mailrust:reader', adopt);
    adopt();
  } else {
    window.addEventListener('resize', () => $$('[data-letter-frame]').forEach(fitFrame));
  }

  // ── Selection ─────────────────────────────────────────────────────────

  const checks = () => $$('[data-row-check]');
  let lastPicked = null;

  function refreshPicked() {
    const all = checks();
    const picked = all.filter((c) => c.checked).length;
    $$('[data-selected-count]').forEach((out) => { out.textContent = picked; });

    // The "all" checkbox reflects the state of the list, not the other way round: checking
    // the last message by hand turns it on by itself.
    const master = $('[data-select-all]');
    if (master) {
      master.checked = picked > 0 && picked === all.length;
      master.indeterminate = picked > 0 && picked < all.length;
    }

    // The whole page is checked, but the message list has more: we offer to
    // select all. Unchecking even one box removes the offer, and with it
    // "all selected": selecting the whole list does not survive selecting one by one.
    const offer = $('[data-pick-all]');
    if (offer) {
      const full = !!master && master.checked;
      const whole = $('[data-whole]');
      if (!full && whole && whole.value === '1') setWhole(false);
      offer.hidden = !full;
      if (full && !(whole && whole.value === '1')) {
        $('[data-pick-all-text]', offer).textContent = offer.dataset.wordPage.replace('{n}', picked);
      }
    }
  }

  // "All N selected": the strip action applies to the whole list. The person
  // does not see messages beyond the page, so such an action
  // asks first and names the number.
  function setWhole(on) {
    const offer = $('[data-pick-all]');
    const whole = $('[data-whole]');
    const bulk = $('#bulk');
    if (!offer || !whole || !bulk) return;
    whole.value = on ? '1' : '';
    $('[data-pick-all-go]', offer).hidden = on;
    $('[data-pick-all-clear]', offer).hidden = !on;
    const picked = checks().filter((c) => c.checked).length;
    $('[data-pick-all-text]', offer).textContent = on
      ? offer.dataset.wordDone
      : offer.dataset.wordPage.replace('{n}', picked);
    if (on) bulk.dataset.confirm = offer.dataset.wordConfirm; else delete bulk.dataset.confirm;
    $$('[data-selected-count]').forEach((out) => { out.textContent = on ? offer.dataset.total : picked; });
  }

  document.addEventListener('click', (event) => {
    if (!event.target.closest) return;
    if (event.target.closest('[data-pick-all-go]')) { setWhole(true); return; }
    if (event.target.closest('[data-pick-all-clear]')) {
      setWhole(false);
      checks().forEach((c) => { c.checked = false; });
      refreshPicked();
      return;
    }
    // A quick button in a row is about one message, whatever is selected.
    if (event.target.closest('[formaction*="?one="]')) setWhole(false);
  }, true);

  document.addEventListener('change', (event) => {
    if (event.target.matches('[data-select-all]')) {
      checks().forEach((c) => { c.checked = event.target.checked; });
      refreshPicked();
    } else if (event.target.matches('[data-row-check]')) {
      refreshPicked();
    }
  });

  document.addEventListener('click', (event) => {
    const box = event.target.closest('[data-row-check]');
    if (!box) return;
    // Shift checks everything between the previous selection and this one, as in any
    // file manager.
    const all = checks();
    if (event.shiftKey && lastPicked && all.includes(lastPicked)) {
      const from = Math.min(all.indexOf(lastPicked), all.indexOf(box));
      const to = Math.max(all.indexOf(lastPicked), all.indexOf(box));
      for (let i = from; i <= to; i++) all[i].checked = box.checked;
    }
    lastPicked = box;
    refreshPicked();
  });

  refreshPicked();

  // ── Search ────────────────────────────────────────────────────────────

  // On a phone "Search all mailboxes" does not fit in the field: the placeholder
  // broke off mid-word. There we put a short one.
  const narrowScreen = window.matchMedia('(max-width: 620px)');
  function fitSearchHint() {
    $$('[data-search-input]').forEach((input) => {
      if (!input.dataset.placeholderLong) input.dataset.placeholderLong = input.placeholder;
      const short = input.dataset.placeholderShort;
      input.placeholder = narrowScreen.matches && short ? short : input.dataset.placeholderLong;
    });
  }
  narrowScreen.addEventListener('change', fitSearchHint);
  fitSearchHint();

  document.addEventListener('click', (event) => {
    const form = $('[data-search]');
    if (!form) return;
    const panel = $('[data-search-panel]', form);
    const toggle = event.target.closest('[data-search-toggle]');

    if (toggle) {
      panel.hidden = !panel.hidden;
      toggle.setAttribute('aria-expanded', panel.hidden ? 'false' : 'true');
      toggle.classList.toggle('is-on', !panel.hidden);
    } else if (!form.contains(event.target) && !panel.hidden) {
      // A click outside removes the panel, otherwise it covers the list.
      panel.hidden = true;
      const button = $('[data-search-toggle]', form);
      if (button) { button.setAttribute('aria-expanded', 'false'); button.classList.remove('is-on'); }
    }

    // Save a search. The query is taken from the page address: it is already put together there
    // by the form with all the filters.
    if (event.target.closest('[data-search-save]')) {
      const query = location.search.replace(/^\?/, '');
      if (!query) return;
      ask({ title: words.search_save_ask, input: $('[data-search-input]', form).value }).then((name) => {
        if (name === null) return;
        post('/searches', { action: 'add', name, query });
      });
    }
  });

  // ── Search by words: suggestions ──────────────────────────────────────
  //
  // Filters are typed right in the field, as in Gmail: `from:olga
  // has:attachment older_than:7d`. The person does not have to remember which words exist:
  // the field suggests them: the words and what they mean, people after
  // `from:`, labels after `label:`, and in an empty field, recent queries.

  // A word and the key of its explanation. The first four are offered in an empty
  // field too: they are used most often.
  const SEARCH_OPS = [
    ['from:', 'sop_from'], ['has:attachment', 'sop_has'], ['is:unread', 'sop_unread'], ['older_than:', 'sop_older'],
    ['to:', 'sop_to'], ['subject:', 'sop_subject'], ['in:', 'sop_in'], ['label:', 'sop_label'],
    ['newer_than:', 'sop_newer'], ['before:', 'sop_before'], ['after:', 'sop_after'],
    ['filename:', 'sop_filename'], ['larger:', 'sop_larger'], ['is:starred', 'sop_starred'], ['is:muted', 'sop_muted'],
  ];
  // What can go after the colon for words with a short list of values.
  const SEARCH_VALUES = {
    in: [['inbox', 'place_inbox'], ['sent', 'place_sent'], ['archive', 'place_archive'],
      ['trash', 'place_trash'], ['spam', 'place_junk'], ['anywhere', 'place_anywhere']],
    is: [['unread', 'sop_unread'], ['read', ''], ['starred', 'sop_starred'], ['muted', 'sop_muted']],
    has: [['attachment', 'sop_has']],
    older_than: [['1d', ''], ['7d', ''], ['1m', ''], ['1y', '']],
    newer_than: [['1d', ''], ['7d', ''], ['1m', ''], ['1y', '']],
  };
  const SEARCH_PEOPLE = ['from', 'to', 'cc', 'от', 'кому', 'копия'];
  const RECENT_KEY = 'mailrust-searches';

  const recentSearches = () => {
    try { return JSON.parse(localStorage.getItem(RECENT_KEY) || '[]').filter((q) => typeof q === 'string'); }
    catch (e) { return []; }
  };

  function rememberSearch(query) {
    const text = query.trim();
    if (!text) return;
    const list = [text].concat(recentSearches().filter((q) => q !== text)).slice(0, 8);
    try { localStorage.setItem(RECENT_KEY, JSON.stringify(list)); } catch (e) { /* no storage, no recent queries */ }
  }

  function searchParts() {
    const form = $('[data-search]');
    if (!form) return null;
    return { form, input: $('[data-search-input]', form), hints: $('[data-search-hints]', form) };
  }

  // The last piece of what was typed is the one being typed now. A space inside
  // quotes does not break a piece: `from:"Olga S` is still one piece.
  function lastPiece(value) {
    let quoted = false;
    let start = 0;
    for (let i = 0; i < value.length; i++) {
      if (value[i] === '"') quoted = !quoted;
      else if (value[i] === ' ' && !quoted) start = i + 1;
    }
    return { start, text: value.slice(start) };
  }

  let searchTimer = null;
  let searchTurn = 0;

  function hideSearchHints(parts) {
    if (!parts || !parts.hints) return;
    parts.hints.hidden = true;
    parts.hints.textContent = '';
  }

  // Suggestion rows: `put` is what replaces the last piece,
  // `go` means search at once (a recent query).
  function paintSearchHints(parts, title, items) {
    parts.hints.textContent = '';
    if (!items.length) { parts.hints.hidden = true; return; }
    if (title) {
      const caption = document.createElement('p');
      caption.className = 'pop__caption caps';
      caption.textContent = title;
      parts.hints.append(caption);
    }
    items.forEach((item) => {
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'pop__item';
      button.dataset.searchHint = item.put;
      if (item.go) button.dataset.searchGo = '';
      const main = document.createElement('span');
      main.className = item.mono ? 'mono truncate' : 'truncate';
      main.textContent = item.label;
      button.append(main);
      if (item.note) {
        const note = document.createElement('span');
        note.className = 'pop__note';
        note.textContent = item.note;
        button.append(note);
      }
      parts.hints.append(button);
    });
    parts.hints.hidden = false;
  }

  function suggestSearch() {
    const parts = searchParts();
    if (!parts || !parts.hints || document.activeElement !== parts.input) return;
    const mine = ++searchTurn;
    const value = parts.input.value;
    const piece = lastPiece(value).text;

    // An empty field: recent queries and the most common filters.
    if (!value.trim()) {
      const recent = recentSearches().slice(0, 5).map((q) => ({ put: q, label: q, go: true }));
      if (recent.length) { paintSearchHints(parts, words.search_recent, recent); return; }
      paintSearchHints(parts, words.search_ops, SEARCH_OPS.slice(0, 4)
        .map(([op, word]) => ({ put: op, label: op, note: words[word] || '', mono: true })));
      return;
    }
    if (!piece) { hideSearchHints(parts); return; }

    const colon = piece.indexOf(':');
    if (colon === -1) {
      // The start of a word: we offer words starting with it, both by
      // the word itself and by its explanation ("from" gives from:).
      const low = piece.toLowerCase();
      if (low.startsWith('-') || low.startsWith('"')) { hideSearchHints(parts); return; }
      const hits = SEARCH_OPS.filter(([op, word]) => op.startsWith(low) || (words[word] || '').toLowerCase().startsWith(low));
      paintSearchHints(parts, '', hits.slice(0, 6).map(([op, word]) => ({ put: op, label: op, note: words[word] || '', mono: true })));
      return;
    }

    const key = piece.slice(0, colon).toLowerCase();
    const typed = piece.slice(colon + 1).replace(/"/g, '');

    // People: from your own correspondence, as in address suggestions.
    if (SEARCH_PEOPLE.includes(key)) {
      if (typed.length < 2) { hideSearchHints(parts); return; }
      fetch('/contacts/suggest?q=' + encodeURIComponent(typed), { credentials: 'same-origin' })
        .then((r) => (r.ok ? r.json() : []))
        .catch(() => [])
        .then((list) => {
          if (mine !== searchTurn) return;
          // A contact group is not a sender: there is nothing to search "from a group".
          const people = list.filter((c) => (c.email || '').includes('@') && !c.note).slice(0, 6);
          paintSearchHints(parts, '', people.map((c) => ({
            put: `${key}:${c.email} `, label: c.name || c.email, note: c.name ? c.email : '',
          })));
        });
      return;
    }

    if (key === 'label' || key === 'метка') {
      let labels = [];
      try { labels = JSON.parse(parts.form.dataset.labels || '[]'); } catch (e) { labels = []; }
      const hits = labels.filter((name) => name.toLowerCase().startsWith(typed.toLowerCase()));
      paintSearchHints(parts, '', hits.slice(0, 8).map((name) => ({
        put: `${key}:${name.includes(' ') ? `"${name}"` : name} `, label: name,
      })));
      return;
    }

    const values = SEARCH_VALUES[key];
    if (values) {
      const hits = values.filter(([name]) => name.startsWith(typed.toLowerCase()) && name !== typed.toLowerCase());
      paintSearchHints(parts, '', hits.map(([name, word]) => ({
        put: `${key}:${name} `, label: `${key}:${name}`, note: word ? (words[word] || '') : '', mono: true,
      })));
      return;
    }
    hideSearchHints(parts);
  }

  // Puts a suggestion in place of the piece being typed. A word with a colon
  // at the end waits for a value: value suggestions appear right away.
  function takeSearchHint(button) {
    const parts = searchParts();
    if (!parts) return;
    if (button.hasAttribute('data-search-go')) {
      parts.input.value = button.dataset.searchHint;
      hideSearchHints(parts);
      parts.form.requestSubmit();
      return;
    }
    const value = parts.input.value;
    const { start } = lastPiece(value);
    const put = button.dataset.searchHint;
    parts.input.value = value.slice(0, start) + put + (put.endsWith(':') || put.endsWith(' ') ? '' : ' ');
    parts.input.focus();
    suggestSearch();
  }

  document.addEventListener('focusin', (event) => {
    if (event.target.matches && event.target.matches('[data-search] [data-search-input]')) suggestSearch();
  });

  document.addEventListener('input', (event) => {
    if (!event.target.matches || !event.target.matches('[data-search] [data-search-input]')) return;
    clearTimeout(searchTimer);
    searchTimer = setTimeout(suggestSearch, 120);
  });

  document.addEventListener('focusout', (event) => {
    if (!event.target.matches || !event.target.matches('[data-search] [data-search-input]')) return;
    const parts = searchParts();
    setTimeout(() => { if (document.activeElement !== (parts && parts.input)) hideSearchHints(parts); }, 150);
  });

  // mousedown, not click: by the time of click the field has already lost focus.
  document.addEventListener('mousedown', (event) => {
    const hint = event.target.closest && event.target.closest('[data-search-hint]');
    if (!hint) return;
    event.preventDefault();
    takeSearchHint(hint);
  });

  // Arrows move through suggestions; Enter and Tab take the selected one. While nothing
  // is selected, Enter searches for what was typed: a suggestion must not
  // get between the person and the search.
  document.addEventListener('keydown', (event) => {
    if (!event.target.matches || !event.target.matches('[data-search] [data-search-input]')) return;
    const parts = searchParts();
    if (!parts || !parts.hints || parts.hints.hidden) return;
    const items = $$('[data-search-hint]', parts.hints);
    const now = items.findIndex((item) => item.classList.contains('is-on'));

    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      const next = now === -1
        ? (event.key === 'ArrowDown' ? 0 : items.length - 1)
        : (now + (event.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length;
      items.forEach((item, index) => item.classList.toggle('is-on', index === next));
    } else if (event.key === 'Enter' && now !== -1) {
      event.preventDefault();
      takeSearchHint(items[now]);
    } else if (event.key === 'Tab' && !event.shiftKey && items.length) {
      event.preventDefault();
      takeSearchHint(items[now === -1 ? 0 : now]);
    } else if (event.key === 'Escape') {
      // The first Esc removes the suggestions, the field stays in use.
      event.stopPropagation();
      hideSearchHints(parts);
    }
  }, true);

  // The query went out: we remember it for "recent".
  document.addEventListener('submit', (event) => {
    if (!event.target.matches || !event.target.matches('[data-search]')) return;
    const input = $('[data-search-input]', event.target);
    if (input) rememberSearch(input.value);
    hideSearchHints(searchParts());
  }, true);

  // Submitting a form that is not in the markup.
  function post(action, fields) {
    const form = document.createElement('form');
    form.method = 'post';
    form.action = action;
    Object.entries(fields).forEach(([name, value]) => {
      const input = document.createElement('input');
      input.type = 'hidden';
      input.name = name;
      input.value = value;
      form.appendChild(input);
    });
    document.body.appendChild(form);
    form.submit();
  }

  // ── Message editor ────────────────────────────────────────────────────
  //
  // Formatting is done by the browser itself, so there is not a single third-party
  // library here. Before sending, the markup is put into a hidden
  // field: the form goes as a normal POST.

  let draftTimer = null;
  let draftSent = '';
  let boundComposer = null;
  // The draft number of the open editor and the save in progress. The number lives
  // here, not only in the form field: the last save goes out when
  // the form is no longer on the page.
  let draftId = 0;
  let saving = Promise.resolve();

  function composerParts() {
    const form = $('[data-composer]');
    if (!form) return null;
    return {
      form,
      editor: $('[data-editor]', form),
      html: $('[data-editor-html]', form),
      text: $('[data-editor-text]', form),
      files: $('[data-files-input]', form),
      list: $('[data-files-list]', form),
      state: $('[data-draft-state]', form),
      id: $('[data-draft-id]', form),
    };
  }

  // The content is transferred both on sending and on autosave: the draft
  // must remember the formatting, not only the words.
  function syncEditor(parts) {
    if (!parts || !parts.editor) return;
    // The text is taken with the quote expanded: collapsed on screen, it is
    // in the message, and visible text does not include hidden text. Otherwise the message
    // text would depend on whether the person peeked into the quote, and that
    // peeking alone would create a draft.
    const holder = parts.editor.closest('.editor');
    const folded = !!holder && holder.classList.contains('is-quote-folded');
    if (folded) holder.classList.remove('is-quote-folded');
    parts.html.value = parts.editor.innerHTML;
    parts.text.value = parts.editor.innerText;
    if (folded) holder.classList.add('is-quote-folded');
  }

  function draftSnapshot(parts) {
    syncEditor(parts);
    const data = new URLSearchParams();
    // Markup is sent along with the text: otherwise bold and lists disappear
    // on every visit to the draft.
    ['account_id', 'to', 'cc', 'bcc', 'subject', 'text', 'html', 'in_reply_to', 'references',
      'from_alias', 'carry_files', 'attach_message', 'reply_id'].forEach((name) => {
      const field = $(`[name="${name}"]`, parts.form);
      data.set(name, field ? field.value : '');
    });
    // Checkboxes and the wait time: only the checked item carries their value,
    // so we ask the form itself, not the first field with that name.
    const picked = new FormData(parts.form);
    ['receipt', 'encrypt', 'sign', 'await_days'].forEach((name) => {
      const value = picked.get(name);
      data.set(name, typeof value === 'string' ? value : '');
    });
    data.set('draft_id', parts.id ? parts.id.value : '0');
    return data;
  }

  // Saves go strictly one after another. Otherwise a second one, sent before the answer
  // to the first, would not know the draft number yet and would create a second draft.
  function sendDraft(data) {
    saving = saving.then(() => {
      if (draftId && data.get('draft_id') === '0') data.set('draft_id', String(draftId));
      // An image is still on its way: the draft it is going to must not
      // vanish because the message has no words yet.
      if (picturesBusy) data.set('keep', '1');
      return fetch('/draft', {
        method: 'POST',
        credentials: 'same-origin',
        // The request survives closing the editor and leaving the page.
        keepalive: true,
        headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
        body: data.toString(),
      })
        .then((r) => (r.ok ? r.json() : null))
        .then((result) => { if (result) draftId = result.id || 0; return result; })
        .catch(() => null);
    });
    return saving;
  }

  function saveDraft() {
    const parts = composerParts();
    if (!parts) return;
    const data = draftSnapshot(parts);
    // Nothing changed since last time: we do not bother the server.
    if (data.toString() === draftSent) return;
    draftSent = data.toString();

    if (parts.state) parts.state.textContent = words.draft_saving;
    sendDraft(data).then((result) => {
      if (!result) { if (parts.state) parts.state.textContent = ''; return; }
      if (parts.id) parts.id.value = result.id;
      if (parts.state) parts.state.textContent = result.id ? words.draft_saved : '';
    });
  }

  // The editor is being closed or replaced by a message: what was typed in the last
  // second is still waiting for its pause and would be lost with the form. We send
  // it now, while the form is in place.
  function flushDraft() {
    clearTimeout(draftTimer);
    const parts = composerParts();
    if (!parts) return;
    const data = draftSnapshot(parts);
    if (data.toString() === draftSent) return;
    draftSent = data.toString();
    sendDraft(data);
  }

  function bindEditor() {
    const parts = composerParts();
    if (!parts || boundComposer === parts.form) return;
    boundComposer = parts.form;
    buildAddrs(parts.form);
    rememberSignature(parts.form);
    draftSent = draftSnapshot(parts).toString();
    draftId = Number(parts.id && parts.id.value) || 0;
    paintFiles(parts);
    // The message was expanded: it no longer belongs in the strip of minimised ones.
    if (draftId) undock(draftId);
  }

  // We save not on every key press but after a pause following the last one:
  // people type in bursts, and a request per letter means a hundred
  // calls per message.
  document.addEventListener('input', (event) => {
    if (!event.target.closest('[data-composer]')) return;
    clearTimeout(draftTimer);
    draftTimer = setTimeout(saveDraft, 1200);
  });

  // Leaving the page is the last chance to save what was typed.
  window.addEventListener('pagehide', () => {
    const parts = composerParts();
    if (!parts) return;
    const data = draftSnapshot(parts);
    if (data.toString() !== draftSent) navigator.sendBeacon('/draft', data);
  });

  // A forgotten attachment. The message says "attached" or "enclosing",
  // but there are no files: we ask before sending: a "see attachment" email without
  // the attachment costs a second email with apologies. We look only at what the
  // person wrote themselves: the quote and the signature do not count.
  const fileWords = /влож|прикреп|прилага|приложен|аттач|attach|enclos/i;

  function mentionsFiles(parts) {
    const own = parts.editor.cloneNode(true);
    $$('blockquote', own).forEach((node) => node.remove());
    // From the signature we strike out only the signature itself, the one that stood when
    // the editor opened. What was typed inside its block (the cursor easily
    // ends up after the signature) stays the person's words.
    const signature = $('[data-signature]', own);
    const pristine = parts.form.dataset.signatureText || '';
    if (signature && pristine) signature.textContent = signature.textContent.split(pristine).join(' ');
    const subject = $('[name=subject]', parts.form);
    return fileWords.test(own.textContent) || fileWords.test(subject ? subject.value : '');
  }

  // What the signature was when it was inserted: by it we later tell the signature
  // from what was added next to it.
  function rememberSignature(form) {
    const block = form && $('[data-editor] [data-signature]', form);
    if (form) form.dataset.signatureText = block ? block.textContent : '';
  }

  // Before sending: is there anyone to write to, are all addresses addresses, and has the
  // subject been forgotten. A message without a subject gets lost among others at the recipient;
  // asking is cheaper than writing a second one after it. A reply has its own subject,
  // so we do not ask for it.
  document.addEventListener('submit', (event) => {
    const form = event.target;
    const button = event.submitter;
    if (!form.matches('[data-composer]') || (button && button.hasAttribute('formaction'))) return;

    if (!addrsReady(form)) {
      event.preventDefault();
      event.stopImmediatePropagation();
      return;
    }
    // An image is still loading: the message would go out with an empty place instead of it.
    if (picturesBusy) {
      event.preventDefault();
      event.stopImmediatePropagation();
      showToast({ text: words.picture_wait, icon: 'hourglass' });
      return;
    }

    const subject = $('[name=subject]', form);
    const reply = $('[name=reply_id]', form);
    if (form.dataset.subjectOk === '1' || !subject || subject.value.trim() || (reply && Number(reply.value) > 0)) return;

    event.preventDefault();
    event.stopImmediatePropagation();
    ask({ title: words.subject_empty, yes: words.subject_send }).then((answer) => {
      if (answer === null) {
        // In a reply under a message the subject is hidden under "More": we show it.
        form.classList.add('is-full');
        subject.focus();
        return;
      }
      form.dataset.subjectOk = '1';
      form.requestSubmit(button || undefined);
    });
  }, true);

  document.addEventListener('submit', (event) => {
    const form = event.target;
    const button = event.submitter;
    // Only sending: "delete draft" has its own address on the button.
    if (!form.matches('[data-composer]') || !button || button.hasAttribute('formaction')) return;
    if (form.dataset.filesOk === '1') return;

    const parts = composerParts();
    const attached = (parts.files && parts.files.files.length > 0) || !!$('.chip', parts.list) || !!$('img', parts.editor);
    if (attached || !mentionsFiles(parts)) return;

    event.preventDefault();
    event.stopImmediatePropagation();
    ask({ title: words.files_forgotten, yes: words.files_send_anyway }).then((answer) => {
      if (answer === null) return;
      // The answer is given: further send steps no longer ask.
      form.dataset.filesOk = '1';
      form.requestSubmit(button);
    });
  }, true);

  // The editor form goes as a whole: the message is sent or the draft
  // deleted. Two things here must match what the server knows.
  //
  // The draft number. A save sent a second ago might not have
  // returned yet, and the form would carry "no draft": the sent message
  // would leave its copy in drafts, and a deleted draft would reappear a moment
  // later. So we first wait for the save in progress.
  //
  // And we save nothing afterwards: after the form is submitted, a late
  // save would create the same draft anew.
  document.addEventListener('submit', (event) => {
    const form = event.target;
    if (!form.matches('[data-composer]')) return;
    const parts = composerParts();
    syncEditor(parts);
    clearTimeout(draftTimer);

    if (form.dataset.settled !== '1') {
      event.preventDefault();
      const button = event.submitter;
      // We continue as a separate task, not right after the promise. When
      // no saves are in flight, the promise is already resolved, and the continuation
      // would run in the middle of dispatching this very submit event, and
      // the browser silently drops a form submission from inside its own submit.
      // That is how the "Send" button did
      // nothing on a mouse click if more than a second had passed since the last letter.
      saving.then(() => setTimeout(() => {
        if (parts.id && draftId) parts.id.value = draftId;
        form.dataset.settled = '1';
        // No need to ask "really delete?" a second time: the answer is given.
        form.dataset.confirmed = '1';
        form.requestSubmit(button || undefined);
      }, 0));
      return;
    }

    delete form.dataset.settled;
    draftSent = draftSnapshot(parts).toString();
  });

  document.addEventListener('click', (event) => {
    const parts = composerParts();
    if (!parts) return;

    const command = event.target.closest('[data-editor-command]');
    if (command) {
      const [name, value] = command.dataset.editorCommand.split(':');
      parts.editor.focus();
      document.execCommand(name, false, value || null);
      syncEditor(parts);
      return;
    }

    if (event.target.closest('[data-editor-link]')) {
      // We remember the selection before the question: the dialog takes focus, and without this
      // the link would land in the wrong place.
      const selection = window.getSelection();
      const range = selection && selection.rangeCount ? selection.getRangeAt(0).cloneRange() : null;
      ask({ title: words.editor_link_ask, input: 'https://' }).then((url) => {
        if (!url || url === 'https://') return;
        parts.editor.focus();
        if (range) { selection.removeAllRanges(); selection.addRange(range); }
        document.execCommand('createLink', false, url);
        syncEditor(parts);
      });
      return;
    }

    if (event.target.closest('[data-copies-toggle]')) {
      const copies = $('[data-copies]', parts.form);
      copies.hidden = !copies.hidden;
      event.target.closest('[data-copies-toggle]').setAttribute('aria-expanded', copies.hidden ? 'false' : 'true');
      if (!copies.hidden) ($('[data-addr-input]', copies) || $('input', copies)).focus();
      return;
    }

    // Snippets. The text is fetched on demand: the markup holds only
    // names, while the bodies can be many and long.
    const snip = event.target.closest('[data-snip]');
    if (snip) {
      fetch('/snippets', {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
        body: new URLSearchParams({ action: 'use', id: snip.dataset.snip }),
      })
        .then((r) => (r.ok ? r.text() : null))
        .then((body) => {
          if (body === null) return;
          parts.editor.focus();
          // At the cursor, not at the end: a snippet usually goes in the middle
          // of a message, between the greeting and the signature.
          document.execCommand('insertHTML', false, body);
          syncEditor(parts);
          closePops();
        });
      return;
    }

    if (event.target.closest('[data-snip-save]')) {
      // We save the selection, and if nothing is selected, the whole message.
      const selection = window.getSelection();
      let html = parts.editor.innerHTML;
      if (selection && selection.rangeCount && !selection.isCollapsed && parts.editor.contains(selection.anchorNode)) {
        const holder = document.createElement('div');
        holder.appendChild(selection.getRangeAt(0).cloneContents());
        html = holder.innerHTML;
      }
      if (!html.trim()) return;
      closePops();
      ask({ title: words.snips_ask, input: '' }).then((title) => {
        if (title === null) return;
        fetch('/snippets', {
          method: 'POST',
          credentials: 'same-origin',
          headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
          body: new URLSearchParams({ action: 'add', title, body: html }),
        });
      });
      return;
    }

    // A file that waited together with the draft lies on the server, so that is where
    // we remove it; it disappears from the page only when the server confirms.
    const kept = event.target.closest('[data-kept-drop]');
    if (kept) {
      const chip = kept.closest('[data-kept-file]');
      fetch('/draft/file/delete', {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
        body: 'file_id=' + encodeURIComponent(chip.dataset.keptFile),
      }).then((reply) => { if (reply.ok) chip.remove(); }).catch(() => {});
      return;
    }

    const drop = event.target.closest('[data-file-drop]');
    if (drop) {
      const box = new DataTransfer();
      Array.from(parts.files.files).forEach((file, index) => {
        if (String(index) !== drop.dataset.fileDrop) box.items.add(file);
      });
      parts.files.files = box.files;
      paintFiles(parts);
    }
  });

  // ── Attachments: by button, drag and drop, from the clipboard ─────────

  function size(bytes) {
    if (bytes < 1024) return bytes + ' B';
    if (bytes < 1048576) return Math.round(bytes / 1024) + ' KB';
    return (bytes / 1048576).toFixed(1) + ' MB';
  }

  function paintFiles(parts) {
    if (!parts || !parts.list) return;
    $$('[data-file-chip]', parts.list).forEach((chip) => chip.remove());
    Array.from(parts.files.files).forEach((file, index) => {
      const chip = document.createElement('span');
      chip.className = 'chip';
      chip.dataset.fileChip = '';
      chip.innerHTML = '<span></span><span class="muted"></span>'
        + '<button class="chip__drop" type="button"><svg class="icon icon--sm" viewBox="0 0 16 16" aria-hidden="true"><use href="#i-close"/></svg></button>';
      chip.children[0].textContent = file.name;
      chip.children[1].textContent = size(file.size);
      chip.children[2].dataset.fileDrop = index;
      chip.children[2].setAttribute('aria-label', file.name);
      parts.list.appendChild(chip);
    });
  }

  function addFiles(parts, files) {
    // The file input's list is read-only: we build a new one, otherwise
    // the previous attachments would be lost.
    const box = new DataTransfer();
    Array.from(parts.files.files).forEach((f) => box.items.add(f));
    Array.from(files).forEach((f) => box.items.add(f));
    parts.files.files = box.files;
    paintFiles(parts);
  }

  document.addEventListener('change', (event) => {
    if (event.target.matches('[data-files-input]')) paintFiles(composerParts());
  });

  ['dragenter', 'dragover'].forEach((type) => document.addEventListener(type, (event) => {
    const form = event.target.closest && event.target.closest('[data-composer]');
    if (!form || !event.dataTransfer || !Array.from(event.dataTransfer.types).includes('Files')) return;
    event.preventDefault();
    form.classList.add('is-dropping');
  }));

  document.addEventListener('dragleave', (event) => {
    const form = event.target.closest && event.target.closest('[data-composer]');
    if (form && !form.contains(event.relatedTarget)) form.classList.remove('is-dropping');
  });

  document.addEventListener('drop', (event) => {
    const form = event.target.closest && event.target.closest('[data-composer]');
    if (!form) return;
    form.classList.remove('is-dropping');
    if (!event.dataTransfer || !event.dataTransfer.files.length) return;
    event.preventDefault();
    addFiles(composerParts(), event.dataTransfer.files);
  });

  // An image from the clipboard: a screenshot comes as a file without a name, so
  // we give the name ourselves. Pasted into the text, it goes into the text, under
  // the paragraph that explains it; everything else becomes files.
  document.addEventListener('paste', (event) => {
    if (!event.target.closest || !event.target.closest('[data-composer]') || !event.clipboardData) return;
    const files = Array.from(event.clipboardData.items)
      .filter((item) => item.kind === 'file')
      .map((item) => item.getAsFile())
      .filter(Boolean)
      .map((file) => (file.name ? file : new File([file], (words.pasted_image || 'image') + '.png', { type: file.type })));
    if (!files.length) return;
    event.preventDefault();
    const parts = composerParts();
    const pictures = event.target.closest('[data-editor]') ? files.filter((file) => PICTURE_TYPES.includes(file.type)) : [];
    const rest = files.filter((file) => !pictures.includes(file));
    pictures.forEach((file) => insertPicture(parts, file));
    if (rest.length) addFiles(parts, rest);
  });

  // ── Cursor in the message text ────────────────────────────────────────
  //
  // The buttons above the text take focus, while the insertion has to go where the person
  // was writing. We remember the place while the cursor is in the text.

  let editorRange = null;

  document.addEventListener('selectionchange', () => {
    const selection = window.getSelection();
    if (!selection || !selection.rangeCount) return;
    const node = selection.anchorNode;
    const holder = node && (node.nodeType === 1 ? node : node.parentElement);
    if (holder && holder.closest('[data-editor]')) editorRange = selection.getRangeAt(0).cloneRange();
  });

  function backToEditor(editor) {
    editor.focus();
    if (editorRange && editor.contains(editorRange.commonAncestorContainer)) {
      const selection = window.getSelection();
      selection.removeAllRanges();
      selection.addRange(editorRange);
    } else {
      caretToOwn(editor);
    }
  }

  // ── Image in the text ─────────────────────────────────────────────────
  //
  // The image lies on the server with the draft, and the text holds a link to
  // it; on sending it travels inside the message. While loading it is shown
  // straight from the file, so the person does not wait at an empty place.

  const PICTURE_TYPES = ['image/png', 'image/jpeg', 'image/gif', 'image/webp'];
  const PICTURE_MAX = 8 * 1024 * 1024;
  // An image in the text is never wider than this: messages are read in narrow windows too.
  const PICTURE_WIDTH = 640;
  let picturesBusy = 0;

  // The draft number: an image has to belong to something, so the draft
  // is created even if the message has no words yet.
  function ensureDraft(parts) {
    if (draftId) return Promise.resolve(draftId);
    const data = draftSnapshot(parts);
    data.set('keep', '1');
    return sendDraft(data).then((result) => {
      const id = (result && result.id) || 0;
      if (id && parts.id) parts.id.value = id;
      return id;
    });
  }

  function pictureTrouble(text) {
    showToast({ text: text || words.picture_failed, icon: 'alert', tone: 'bad' });
  }

  function insertPicture(parts, file) {
    if (!parts || !parts.editor) return Promise.resolve();
    if (!PICTURE_TYPES.includes(file.type)) { pictureTrouble(words.picture_not_image); return Promise.resolve(); }
    if (file.size > PICTURE_MAX) { pictureTrouble(words.picture_heavy); return Promise.resolve(); }

    const local = URL.createObjectURL(file);
    const img = document.createElement('img');
    img.dataset.pending = '';
    img.alt = (file.name || '').replace(/\.[a-z0-9]+$/i, '');
    img.addEventListener('load', () => {
      if (img.naturalWidth && !img.hasAttribute('width')) img.setAttribute('width', Math.min(img.naturalWidth, PICTURE_WIDTH));
    }, { once: true });
    img.src = local;

    // We insert the node ourselves, not with a browser command: that one puts the image sometimes in
    // a paragraph, sometimes next to it, and the text after it ends up outside paragraphs.
    backToEditor(parts.editor);
    const selection = window.getSelection();
    const range = selection.rangeCount ? selection.getRangeAt(0) : null;
    if (range && parts.editor.contains(range.commonAncestorContainer)) {
      range.deleteContents();
      if (range.startContainer === parts.editor) {
        // The cursor is between paragraphs: the image becomes its own paragraph.
        const line = document.createElement('p');
        line.append(img);
        range.insertNode(line);
      } else {
        range.insertNode(img);
      }
      range.setStartAfter(img);
      range.collapse(true);
      selection.removeAllRanges();
      selection.addRange(range);
      editorRange = range.cloneRange();
    } else {
      const line = document.createElement('p');
      line.append(img);
      parts.editor.prepend(line);
    }

    picturesBusy += 1;
    return ensureDraft(parts)
      .then((id) => {
        if (!id) throw new Error('');
        const body = new FormData();
        body.set('draft_id', id);
        body.set('file', file, file.name || 'image.png');
        return fetch('/draft/picture', { method: 'POST', credentials: 'same-origin', body });
      })
      .then((reply) => {
        if (reply.status === 413) throw new Error(words.picture_heavy);
        return reply.ok ? reply.json() : null;
      })
      .then((result) => {
        if (!result || !result.ok) throw new Error((result && result.error) || '');
        img.src = result.url;
        img.removeAttribute('data-pending');
      })
      .catch((error) => {
        img.remove();
        pictureTrouble(error && error.message);
      })
      .then(() => {
        picturesBusy -= 1;
        URL.revokeObjectURL(local);
        syncEditor(parts);
        if (parts.form.isConnected) saveDraft();
      });
  }

  document.addEventListener('change', (event) => {
    const input = event.target;
    if (!input.matches || !input.matches('[data-picture-input]')) return;
    const parts = composerParts();
    Array.from(input.files).forEach((file) => insertPicture(parts, file));
    // The field is cleared: the same image can be chosen a second time.
    input.value = '';
    closePops();
  });

  // ── Emoji ─────────────────────────────────────────────────────────────
  //
  // Our own panel instead of the system one: the system one differs for everyone, and some
  // computers do not have it at all. The set is what is common in correspondence, without search:
  // six tabs scroll faster than a name can be typed.

  const EMOJI = [
    '😀 😃 😄 😁 😆 😅 😂 🤣 🙂 🙃 😉 😊 😇 🥰 😍 😘 😋 😛 😜 🤪 🤗 🤭 🤫 🤔 🤐 😐 😑 😶 😏 😒 🙄 😬 😌 😔 😪 😴 😷 🤒 🤕 🤢 🥵 🥶 🥴 😵 🤯 🤠 🥳 😎 🤓 🧐 😕 😟 🙁 😮 😯 😲 😳 🥺 😢 😭 😱 😖 😣 😞 😓 😩 😫 🥱 😤 😡 😠 🤬',
    '👍 👎 👌 ✌️ 🤞 🤟 🤘 🤙 👈 👉 👆 👇 ☝️ ✋ 🤚 🖐️ 🖖 👋 🤝 🙏 ✍️ 💪 👏 🙌 👐 🤲 🤦 🤷 🙋 🙇 💁 🙅 🙆 👀 🧠 🫡 🫶',
    '❤️ 🧡 💛 💚 💙 💜 🖤 🤍 🤎 💔 ❣️ 💕 💞 💓 💗 💖 💘 💝 🎉 🎊 🎁 🎂 🎈 ✨ 🎯 🏆 🥇 🥈 🥉 🏅 ⚽ 🏀 🎮 🎲 🎵 🎶 🎤 🎬 📷',
    '☀️ 🌤️ ⛅ 🌧️ ⛈️ ❄️ 🌈 🔥 💧 🌊 🌍 🌙 ⭐ 🌸 🌹 🌻 🌲 🌴 🍀 🐶 🐱 🐭 🐻 🐼 🦊 🐸 🐵 🦄 🐝 🦋 🍎 🍊 🍋 🍌 🍉 🍇 🍓 🍒 🥑 🍅 🍞 🧀 🍳 🍔 🍟 🍕 🥗 🍝 🍣 🍰 🍪 🍫 🍩 ☕ 🍵 🍺 🍷 🥂 🍾',
    '💼 📎 📌 📁 📂 📄 📊 📈 📉 📅 🗓️ ⏰ ⌛ 📧 ✉️ 📨 📩 📞 📱 💻 🖥️ 🖨️ 🔑 🔒 🔓 🔍 💡 🔧 ⚙️ 🧰 🚀 ✈️ 🚗 🏠 🏢 💰 💳 🧾 📦 🛒',
    '✅ ❌ ❗ ❓ ⚠️ ⛔ 🚫 💯 🆗 🆕 🔴 🟠 🟡 🟢 🔵 ⚫ ⚪ ➡️ ⬅️ ⬆️ ⬇️ ↩️ 🔁 ➕ ➖ ✔️ ☑️ ™️ ©️ ®️',
  ].map((line) => line.split(' '));
  const EMOJI_KEY = 'mailrust-emoji';
  const EMOJI_RECENT = 16;

  function recentEmoji() {
    try {
      const list = JSON.parse(localStorage.getItem(EMOJI_KEY) || '[]');
      return Array.isArray(list) ? list.filter((item) => typeof item === 'string').slice(0, EMOJI_RECENT) : [];
    } catch (error) { return []; }
  }

  function rememberEmoji(emoji) {
    const list = [emoji].concat(recentEmoji().filter((item) => item !== emoji)).slice(0, EMOJI_RECENT);
    try { localStorage.setItem(EMOJI_KEY, JSON.stringify(list)); } catch (error) { /* out of space, we will manage */ }
  }

  function emojiGroups() {
    const recent = recentEmoji();
    return (recent.length ? [recent] : []).concat(EMOJI);
  }

  function paintEmojiGrid(panel, index) {
    const grid = $('.emoji__grid', panel);
    $$('[data-emoji-tab]', panel).forEach((tab) => tab.classList.toggle('is-on', Number(tab.dataset.emojiTab) === index));
    grid.replaceChildren(...(emojiGroups()[index] || []).map((emoji) => {
      const item = document.createElement('button');
      item.type = 'button';
      item.className = 'emoji__item';
      item.dataset.emojiPut = emoji;
      item.textContent = emoji;
      return item;
    }));
    grid.scrollTop = 0;
  }

  // The panel is drawn on every opening: "recent" changes in the meantime.
  function paintEmoji(panel) {
    const recent = recentEmoji().length > 0;
    const tabs = document.createElement('div');
    tabs.className = 'emoji__tabs';
    emojiGroups().forEach((list, index) => {
      const tab = document.createElement('button');
      tab.type = 'button';
      tab.className = 'emoji__tab';
      tab.dataset.emojiTab = index;
      if (recent && index === 0) {
        tab.innerHTML = iconMarkup('clock');
        tab.setAttribute('aria-label', words.emoji_recent || '');
      } else {
        tab.textContent = list[0];
      }
      tabs.append(tab);
    });
    const grid = document.createElement('div');
    grid.className = 'emoji__grid';
    panel.replaceChildren(tabs, grid);
    paintEmojiGrid(panel, 0);
  }

  document.addEventListener('toggle', (event) => {
    const pop = event.target;
    if (!pop.matches || !pop.matches('[data-menu]') || !pop.open) return;
    const panel = $('[data-emoji]', pop);
    if (panel) paintEmoji(panel);
  }, true);

  // A click on an emoji must not take the cursor out of the text.
  document.addEventListener('mousedown', (event) => {
    if (event.target.closest && event.target.closest('[data-emoji-put], [data-emoji-tab]')) event.preventDefault();
  });

  document.addEventListener('click', (event) => {
    const tab = event.target.closest('[data-emoji-tab]');
    if (tab) { paintEmojiGrid(tab.closest('[data-emoji]'), Number(tab.dataset.emojiTab)); return; }

    const put = event.target.closest('[data-emoji-put]');
    if (!put) return;
    const emoji = put.dataset.emojiPut;
    const panel = put.closest('[data-emoji]');
    rememberEmoji(emoji);

    // The same panel under a message is a reaction, not text.
    if (panel.dataset.react) {
      closePops();
      sendReaction(panel.dataset.react, emoji);
      return;
    }
    const form = panel.closest('[data-composer]');
    const editor = form && $('[data-editor]', form);
    if (!editor) return;
    backToEditor(editor);
    document.execCommand('insertText', false, emoji);
  });

  // ── Reactions ─────────────────────────────────────────────────────────
  //
  // An emoji under a message instead of a reply. The server queues the message with it
  // for the same seconds as a normal one, hence "undo".

  function paintReactions(id, list) {
    $$(`[data-reacts="${id}"]`).forEach((holder) => {
      $$('.chip--react', holder).forEach((chip) => chip.remove());
      const add = $(':scope > [data-menu]', holder);
      (list || []).forEach((item) => {
        const chip = document.createElement('span');
        chip.className = 'chip chip--react' + (item.mine ? ' is-mine' : '');
        chip.dataset.tip = item.who;
        chip.dataset.tipSide = 'top';
        chip.innerHTML = '<span class="reacts__emoji"></span>';
        chip.firstElementChild.textContent = item.emoji;
        if (item.count > 1) {
          const count = document.createElement('span');
          count.textContent = item.count;
          chip.append(count);
        }
        if (add) add.before(chip); else holder.append(chip);
      });
    });
  }

  function refreshReactions(id) {
    return fetch(`/message/${id}/reactions`, { credentials: 'same-origin' })
      .then((reply) => (reply.ok ? reply.json() : null))
      .then((result) => { if (result && result.ok) paintReactions(id, result.reactions); })
      .catch(() => {});
  }

  function sendReaction(id, emoji) {
    return fetch(`/message/${id}/react`, {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
      body: new URLSearchParams({ emoji }),
    })
      .then((reply) => (reply.ok ? reply.json() : null))
      .catch(() => null)
      .then((result) => {
        if (!result || !result.ok) {
          showToast({ text: (result && result.error) || words.react_failed, icon: 'alert', tone: 'bad' });
          return;
        }
        paintReactions(id, result.reactions);
        showToast({
          text: words.react_sent,
          icon: 'send',
          life: result.grace || 6,
          act: words.undo_cancel,
          onAct: () => {
            fetch(`/outbox/${result.queued}/cancel`, { method: 'POST', credentials: 'same-origin' })
              .catch(() => null)
              .then(() => refreshReactions(id));
          },
        });
      });
  }

  // ── Minimised messages ────────────────────────────────────────────────
  //
  // A message put aside for a minute collapses into a row of the side
  // panel and waits there: you look at what you need and get back to it with one
  // click. There can be several minimised ones. The message itself lies in
  // drafts; the panel only remembers which of them are in view, in this
  // browser. The list stands in the side panel, not on top of the screen: at the bottom
  // right are the message buttons, and nothing should cover them.

  const DOCK_KEY = 'mailrust-dock';
  const DOCK_MAX = 6;
  // What was shown last time: the panel is redrawn with every
  // screen, and the list must appear at once, without waiting for an answer.
  let dockShown = [];

  function dockIds() {
    try {
      const list = JSON.parse(localStorage.getItem(DOCK_KEY) || '[]');
      return Array.isArray(list) ? list.filter((id) => Number.isInteger(id) && id > 0) : [];
    } catch (error) { return []; }
  }

  function dockSave(ids) {
    try { localStorage.setItem(DOCK_KEY, JSON.stringify(ids.slice(-DOCK_MAX))); } catch (error) { /* we will live without the strip */ }
  }

  function drawDock(list) {
    const dock = $('[data-dock]');
    const holder = dock && $('[data-dock-list]', dock);
    if (!holder) return;
    holder.replaceChildren(...list.map((item) => {
      const cell = document.createElement('span');
      cell.className = 'dock__item';
      cell.innerHTML = `<a class="nav__item dock__open" data-compose data-dock-open>${iconMarkup('pen')}<span class="truncate"></span></a>`
        + `<button class="btn btn--icon btn--sm dock__drop" type="button" data-tip-side="right">${iconMarkup('close')}</button>`;
      const link = cell.firstElementChild;
      link.href = '/mail?compose=draft&id=' + item.id;
      link.lastElementChild.textContent = item.title;
      const drop = cell.lastElementChild;
      drop.dataset.dockDrop = item.id;
      drop.dataset.tip = words.dock_drop || '';
      drop.setAttribute('aria-label', words.dock_drop || '');
      return cell;
    }));
    dock.hidden = !list.length;
  }

  function paintDock() {
    const ids = dockIds();
    // At once, what we know; the server will correct it.
    dockShown = dockShown.filter((item) => ids.includes(item.id));
    drawDock(dockShown);
    if (!ids.length) return Promise.resolve();
    return fetch('/draft/dock?ids=' + ids.join(','), { credentials: 'same-origin' })
      .then((reply) => (reply.ok ? reply.json() : null))
      .then((list) => {
        if (!list) return;
        // Messages that no longer exist (sent, deleted from another
        // device) drop out of the list by themselves. Those minimised during the
        // request stay: the server has not been asked about them yet.
        const asked = new Set(ids);
        const alive = new Set(list.map((item) => item.id));
        dockSave(dockIds().filter((id) => alive.has(id) || !asked.has(id)));
        dockShown = list;
        drawDock(list);
      })
      .catch(() => {});
  }

  function undock(id) {
    const ids = dockIds();
    if (!ids.includes(id)) return;
    dockSave(ids.filter((other) => other !== id));
    paintDock();
  }

  // Minimise the open editor: the message is saved as is (an empty one
  // too, otherwise there would be nothing to minimise) and goes into the strip.
  function minimizeComposer() {
    const parts = composerParts();
    if (!parts) return;
    clearTimeout(draftTimer);
    const data = draftSnapshot(parts);
    // We count this as saved: closing the editor must not send the same
    // a second time and, finding the message empty, erase it.
    draftSent = data.toString();
    data.set('keep', '1');
    const title = ($('[name=subject]', parts.form) || { value: '' }).value.trim() || parts.form.dataset.title || '';
    sendDraft(data).then((result) => {
      const id = (result && result.id) || 0;
      if (id) {
        dockSave(dockIds().filter((other) => other !== id).concat(id));
        dockShown = dockShown.filter((item) => item.id !== id).concat({ id, title });
      }
      if (parts.form.isConnected) {
        if (parts.form.hasAttribute('data-inline')) {
          closeReply();
        } else {
          const close = $('[data-close]', parts.form);
          closeReader(close ? close.getAttribute('href') : '/mail');
        }
      }
      paintDock();
      // There is no side panel on screen (phone: it slides out), so we say
      // where the message went.
      const rail = $('[data-rail]');
      const hidden = !rail || getComputedStyle(rail).visibility === 'hidden' || rail.getBoundingClientRect().right <= 0;
      if (id && hidden) showToast({ text: words.dock_done, icon: 'minimize' });
    });
  }

  document.addEventListener('click', (event) => {
    if (event.target.closest('[data-compose-min]')) { minimizeComposer(); return; }
    const drop = event.target.closest('[data-dock-drop]');
    if (drop) undock(Number(drop.dataset.dockDrop));
  });

  // The side panel arrives anew with every screen, and the list with it.
  document.addEventListener('mailrust:screen', () => paintDock());


  // ── Recipients as chips ───────────────────────────────────────────────
  //
  // An address typed to the end becomes a chip: it is visible in full,
  // removed with one press, and a typo is noticeable before sending, not in
  // the mail server's answer. The form field stays the same, a line of
  // comma-separated addresses, only it is hidden and the script writes into it.
  // Without the script the form works as before: with one field.

  // Splits a line of addresses. A comma inside quotes and angle brackets
  // does not split recipients: `"Smith, John" <john@…>` is one person.
  function splitAddresses(text) {
    const out = [];
    let now = '';
    let quoted = false;
    let angle = false;
    Array.from(text).forEach((ch) => {
      if (ch === '"') quoted = !quoted;
      else if (ch === '<' && !quoted) angle = true;
      else if (ch === '>' && !quoted) angle = false;
      if ((ch === ',' || ch === ';' || ch === '\n' || ch === '\r') && !quoted && !angle) {
        if (now.trim()) out.push(now.trim());
        now = '';
      } else now += ch;
    });
    if (now.trim()) out.push(now.trim());
    return out;
  }

  const ADDRESS = /^[^\s@<>(),;:"]+@[^\s@<>(),;:"]+\.[^\s@<>(),;:".]+$/;

  // A recipient from a piece of the line: "Name <address>" or just an address.
  function readAddress(piece) {
    const named = piece.match(/^\s*"?([^"<]*?)"?\s*<\s*([^<>]*?)\s*>\s*$/);
    const email = (named ? named[2] : piece).trim();
    return { name: named ? named[1].trim() : '', email, ok: ADDRESS.test(email) };
  }

  function addrParts(target) {
    const holder = target && target.closest && target.closest('[data-addr]');
    if (!holder) return null;
    return {
      holder,
      // The hidden form field: addresses separated by commas, as the server expects.
      store: $('[data-addr-store]', holder),
      box: $('.addr', holder),
      input: $('[data-addr-input]', holder) || $('input', holder),
      hints: $('[data-addr-hints]', holder),
    };
  }

  const addrChips = (parts) => $$('[data-addr-chip]', parts.box);

  // Everything in the line goes into the form field: the chips and what is still
  // being typed. An unfinished address also goes into the draft.
  function syncAddr(parts, quiet = false) {
    const list = addrChips(parts).map((chip) => chip.dataset.addrChip);
    const tail = parts.input.value.trim();
    if (tail) list.push(tail);
    const value = list.join(', ');
    if (parts.store.value === value) return;
    parts.store.value = value;
    // The field changed not by hand, so we announce it ourselves: on this event
    // the message is saved as a draft.
    if (!quiet) parts.store.dispatchEvent(new Event('input', { bubbles: true }));
  }

  function addrChip(person) {
    const chip = document.createElement('span');
    chip.className = 'chip chip--addr' + (person.ok ? '' : ' is-bad');
    chip.dataset.addrChip = person.email;
    chip.draggable = true;
    chip.innerHTML = '<button class="chip__text" type="button" tabindex="-1" data-addr-edit></button>'
      + `<button class="chip__drop" type="button" tabindex="-1" data-addr-drop>${iconMarkup('close', 'icon--sm')}</button>`;
    const text = chip.firstElementChild;
    text.textContent = person.name || person.email;
    // The address is under the name: whom exactly the message goes to shows on hover.
    if (person.name && person.name !== person.email) text.dataset.tip = person.email;
    if (!person.ok) text.dataset.tip = words.addr_bad || '';
    chip.lastElementChild.setAttribute('aria-label', (words.addr_drop || '') + ' ' + person.email);
    return chip;
  }

  // Puts a recipient as a chip before the input field. Someone already in the line
  // is not added a second time.
  function putAddr(parts, person) {
    if (!person.email) return;
    const known = addrChips(parts).find((chip) => chip.dataset.addrChip.toLowerCase() === person.email.toLowerCase());
    if (known) return;
    const names = addrNames(parts.holder);
    const name = person.name || names[person.email.toLowerCase()] || '';
    const chip = addrChip({ ...person, name });
    parts.input.before(chip);
    if (!name && person.ok) nameAddr(parts.holder, chip);
  }

  // The address was typed by hand, so the page does not know the name. We ask the address
  // book: a familiar person on a chip is recognised by name, not by address.
  function nameAddr(holder, chip) {
    const email = chip.dataset.addrChip;
    fetch('/contacts/suggest?q=' + encodeURIComponent(email), { credentials: 'same-origin' })
      .then((reply) => (reply.ok ? reply.json() : []))
      .then((list) => {
        const known = list.find((contact) => !contact.note && contact.name
          && String(contact.email).toLowerCase() === email.toLowerCase());
        if (!known || !chip.isConnected) return;
        addrNames(holder)[email.toLowerCase()] = known.name;
        const text = $('[data-addr-edit]', chip);
        text.textContent = known.name;
        text.dataset.tip = email;
      })
      .catch(() => {});
  }

  // Names of recipients the server knows from the address book.
  function addrNames(holder) {
    const form = holder.closest('[data-composer]');
    if (!form) return {};
    if (!form.addrNames) {
      try { form.addrNames = JSON.parse(form.dataset.names || '{}'); } catch (error) { form.addrNames = {}; }
    }
    return form.addrNames;
  }

  // What was typed in the field becomes chips. `keepTail` leaves the last piece in
  // the field: it is still being typed.
  function commitAddr(parts, keepTail = false) {
    const raw = parts.input.value;
    const pieces = splitAddresses(raw);
    const open = keepTail && !/[,;\n\r]\s*$/.test(raw) ? pieces.pop() || '' : '';
    pieces.forEach((piece) => putAddr(parts, readAddress(piece)));
    parts.input.value = open;
    syncAddr(parts);
    // The address is finished, so suggestions for it are no longer needed: left on
    // screen, they would intercept the next click.
    if (!open) {
      clearTimeout(hintTimer);
      if (parts.hints) hideHints(parts);
    }
  }

  function pickAddrChip(parts, chip) {
    addrChips(parts).forEach((other) => other.classList.toggle('is-picked', other === chip));
  }

  // Turns an address field into a line of chips. Called on every showing
  // of the editor; a line already built is not touched a second time.
  function buildAddr(holder) {
    if ($('.addr', holder)) return;
    const store = $('input', holder);
    if (!store) return;

    const box = document.createElement('div');
    box.className = 'addr';
    const input = document.createElement('input');
    input.className = 'addr__input';
    input.type = 'text';
    input.autocomplete = 'off';
    input.spellcheck = false;
    input.dataset.addrInput = '';
    // The row label and the cursor on opening move to the visible field.
    input.id = store.id;
    store.removeAttribute('id');
    if (store.hasAttribute('autofocus')) { input.setAttribute('autofocus', ''); store.removeAttribute('autofocus'); }
    store.dataset.addrStore = '';
    store.required = false;
    store.type = 'hidden';
    box.append(input);
    store.after(box);

    const parts = addrParts(holder);
    splitAddresses(store.value).forEach((piece) => putAddr(parts, readAddress(piece)));
    syncAddr(parts, true);
  }

  function buildAddrs(form) {
    $$('[data-addr]', form).forEach(buildAddr);
  }

  // Whether there is anyone to write to and all addresses look like addresses. Says what
  // is wrong and puts the cursor where it can be fixed.
  function addrsReady(form) {
    const lines = $$('[data-addr]', form).map((holder) => addrParts(holder)).filter((parts) => parts.box);
    if (!lines.length) return true;
    lines.forEach((parts) => commitAddr(parts));

    const bad = lines.find((parts) => $('[data-addr-chip].is-bad', parts.box));
    const empty = !addrChips(lines[0]).length;
    if (!bad && !empty) return true;

    const where = bad || lines[0];
    const copies = where.holder.closest('[data-copies]');
    if (copies) copies.hidden = false;
    where.input.focus();
    showToast({ text: bad ? words.addr_bad : words.addr_none, icon: 'alert', tone: 'bad' });
    return false;
  }

  // ── Address suggestions ───────────────────────────────────────────────
  //
  // They come from your own correspondence, so the list is short and to the point.
  // The request goes after a pause in typing.

  let hintTimer = null;

  const hintParts = addrParts;

  function hideHints(parts) { parts.hints.hidden = true; parts.hints.innerHTML = ''; }

  // A suggestion is taken instead of what was typed. A group has many addresses:
  // each becomes its own chip.
  function putHint(parts, email, name) {
    const people = splitAddresses(email).map(readAddress);
    if (people.length === 1) people[0].name = name || '';
    if (parts.box) {
      people.forEach((person) => putAddr(parts, person));
      parts.input.value = '';
      syncAddr(parts);
    } else {
      const list = parts.input.value.split(/[,;]/);
      list[list.length - 1] = ' ' + email;
      parts.input.value = list.join(',').replace(/^\s+/, '') + ', ';
      parts.input.dispatchEvent(new Event('input', { bubbles: true }));
    }
    hideHints(parts);
    parts.input.focus();
  }

  document.addEventListener('input', (event) => {
    const parts = hintParts(event.target);
    if (!parts || event.target !== parts.input) return;

    if (parts.box) {
      pickAddrChip(parts, null);
      const typed = parts.input.value;
      // A separator was typed: the address is finished. A space after a complete
      // address is a separator too: that is how it gets pasted in one move.
      if (/[,;\n\r]/.test(typed)) commitAddr(parts, true);
      else if (/\s$/.test(typed) && ADDRESS.test(typed.trim())) commitAddr(parts);
      else syncAddr(parts);
    }

    clearTimeout(hintTimer);
    const tail = parts.input.value.split(/[,;]/).pop().trim();
    if (tail.length < 2) { hideHints(parts); return; }

    hintTimer = setTimeout(() => {
      fetch('/contacts/suggest?q=' + encodeURIComponent(tail), { credentials: 'same-origin' })
        .then((r) => (r.ok ? r.json() : []))
        .then((list) => {
          // While we waited for the answer, what was typed may have become a chip.
          if (!list.length || parts.input.value.split(/[,;]/).pop().trim() !== tail) { hideHints(parts); return; }
          parts.hints.innerHTML = '';
          list.forEach((contact, index) => {
            const item = document.createElement('button');
            item.type = 'button';
            item.className = 'pop__item' + (index === 0 ? ' is-on' : '');
            item.dataset.addrPick = contact.email;
            // A group's name is the group's title, not a person's.
            item.dataset.addrName = contact.note ? '' : (contact.name || '');
            item.innerHTML = '<span></span><span class="pop__note"></span>';
            item.children[0].textContent = contact.name || contact.email;
            // A group shows how many people it has instead of an address: the addresses themselves
            // do not fit in a suggestion row. An address from the shared
            // directory shows where it came from: the person did not save it themselves.
            item.children[1].textContent = contact.note
              || [contact.name ? contact.email : '', contact.mark || ''].filter(Boolean).join(' · ');
            parts.hints.appendChild(item);
          });
          parts.hints.hidden = false;
        })
        .catch(() => hideHints(parts));
    }, 180);
  });

  document.addEventListener('mousedown', (event) => {
    const item = event.target.closest('[data-addr-pick]');
    if (!item) return;
    // mousedown, not click: by the time of click the field has already lost focus and
    // the suggestions are hidden.
    event.preventDefault();
    putHint(hintParts(item), item.dataset.addrPick, item.dataset.addrName);
  });

  document.addEventListener('focusout', (event) => {
    const parts = hintParts(event.target);
    if (!parts) return;
    setTimeout(() => {
      hideHints(parts);
      // Leaving the field with an unfinished address turns it into a chip:
      // a valid one stays as is, an invalid one will be visible.
      if (parts.box && parts.holder.isConnected && document.activeElement !== parts.input) {
        commitAddr(parts);
        pickAddrChip(parts, null);
      }
    }, 120);
  });

  // Arrows move through suggestions, Enter and Tab take the selected one.
  document.addEventListener('keydown', (event) => {
    const parts = event.target.closest && hintParts(event.target);
    if (!parts || event.target !== parts.input) return;
    const items = parts.hints.hidden ? [] : $$('[data-addr-pick]', parts.hints);
    const now = items.findIndex((item) => item.classList.contains('is-on'));

    if (items.length && (event.key === 'ArrowDown' || event.key === 'ArrowUp')) {
      event.preventDefault();
      const next = (now + (event.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length;
      items.forEach((item, index) => item.classList.toggle('is-on', index === next));
      return;
    }
    if (items.length && (event.key === 'Enter' || event.key === 'Tab') && now !== -1) {
      event.preventDefault();
      putHint(parts, items[now].dataset.addrPick, items[now].dataset.addrName);
      return;
    }
    if (items.length && event.key === 'Escape') {
      event.stopPropagation();
      hideHints(parts);
      return;
    }
    if (!parts.box) return;

    const typed = parts.input.value.trim();
    if (event.key === 'Enter') {
      // Enter in the address line finishes the address rather than sending the message.
      event.preventDefault();
      if (typed) commitAddr(parts);
    } else if (event.key === 'Tab' && typed) {
      commitAddr(parts);
    } else if (event.key === ' ' && ADDRESS.test(typed) && parts.input.selectionStart === parts.input.value.length) {
      // A space after a complete address works like a comma.
      event.preventDefault();
      commitAddr(parts);
    } else if (event.key === 'Backspace' && !parts.input.value) {
      // Erasing a recipient takes two presses: the first shows whom the second
      // will erase. One extra press in an empty field must not remove anyone.
      const chips = addrChips(parts);
      const picked = chips.find((chip) => chip.classList.contains('is-picked'));
      event.preventDefault();
      if (picked) { picked.remove(); syncAddr(parts); }
      else if (chips.length) pickAddrChip(parts, chips[chips.length - 1]);
    } else if (event.key.length === 1 || event.key === 'Escape') {
      pickAddrChip(parts, null);
    }
  }, true);

  // A list of addresses from the clipboard becomes chips at once, together with what was already
  // typed in the field.
  document.addEventListener('paste', (event) => {
    const parts = event.target.closest && addrParts(event.target);
    if (!parts || !parts.box || event.target !== parts.input || !event.clipboardData) return;
    const text = event.clipboardData.getData('text');
    if (!/[,;\n\r<]/.test(text) && !ADDRESS.test(text.trim())) return;
    event.preventDefault();
    const field = parts.input;
    field.value = field.value.slice(0, field.selectionStart) + text + field.value.slice(field.selectionEnd);
    commitAddr(parts);
  });

  document.addEventListener('click', (event) => {
    const parts = event.target.closest && addrParts(event.target);
    if (!parts || !parts.box) return;

    const chip = event.target.closest('[data-addr-chip]');
    if (chip && event.target.closest('[data-addr-drop]')) {
      chip.remove();
      syncAddr(parts);
      parts.input.focus();
      return;
    }
    // A click on a recipient returns it to the field, to be corrected.
    if (chip && event.target.closest('[data-addr-edit]')) {
      commitAddr(parts);
      const email = chip.dataset.addrChip;
      chip.remove();
      parts.input.value = email;
      syncAddr(parts);
      parts.input.focus();
      parts.input.setSelectionRange(email.length, email.length);
      return;
    }
    // A click outside the chips goes to the input field: the whole line is the field.
    if (event.target === parts.box || event.target === parts.holder) parts.input.focus();
  });

  // A recipient is dragged with the mouse from "To" to "Cc" and back.
  const ADDR_DRAG = 'application/x-mailrust-addr';
  let draggedAddr = null;

  document.addEventListener('dragstart', (event) => {
    const chip = event.target.closest && event.target.closest('[data-addr-chip]');
    if (!chip || !event.dataTransfer) return;
    draggedAddr = chip;
    event.dataTransfer.setData(ADDR_DRAG, chip.dataset.addrChip);
    event.dataTransfer.setData('text/plain', chip.dataset.addrChip);
    event.dataTransfer.effectAllowed = 'move';
  });

  document.addEventListener('dragover', (event) => {
    const parts = draggedAddr && event.target.closest && addrParts(event.target);
    if (!parts || !parts.box || !event.dataTransfer || !Array.from(event.dataTransfer.types).includes(ADDR_DRAG)) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = 'move';
    parts.holder.classList.add('is-drop');
  });

  document.addEventListener('dragleave', (event) => {
    const holder = event.target.closest && event.target.closest('[data-addr]');
    if (holder && !holder.contains(event.relatedTarget)) holder.classList.remove('is-drop');
  });

  document.addEventListener('drop', (event) => {
    const parts = draggedAddr && event.target.closest && addrParts(event.target);
    if (!parts || !parts.box) return;
    event.preventDefault();
    parts.holder.classList.remove('is-drop');
    const chip = draggedAddr;
    const from = addrParts(chip);
    if (from && from.holder !== parts.holder) {
      const text = $('[data-addr-edit]', chip);
      const name = text && text.dataset.tip && !chip.classList.contains('is-bad') ? text.textContent : '';
      putAddr(parts, { ...readAddress(chip.dataset.addrChip), name });
      chip.remove();
      syncAddr(from);
      syncAddr(parts);
    }
  });

  document.addEventListener('dragend', () => {
    draggedAddr = null;
    $$('[data-addr].is-drop').forEach((holder) => holder.classList.remove('is-drop'));
  });

  // ── Attachment preview ────────────────────────────────────────────────

  const peek = $('[data-peek]');

  function closePeek() {
    if (!peek || peek.hidden) return false;
    peek.hidden = true;
    // We remove the content rather than hide it: otherwise a PDF keeps living in
    // an invisible frame and holding memory.
    $('[data-peek-stage]', peek).innerHTML = '';
    return true;
  }

  function openPeek({ url, kind, title, text }) {
    if (!peek) return;
    const stage = $('[data-peek-stage]', peek);
    const save = $('[data-peek-save]', peek);
    stage.innerHTML = '';
    $('[data-peek-name]', peek).textContent = title || '';
    if (save) {
      save.hidden = !url;
      if (url) { save.href = url.replace('?view=1', ''); save.setAttribute('download', title || ''); }
    }

    if (text !== undefined) {
      const pre = document.createElement('pre');
      pre.className = 'peek__text';
      pre.textContent = text;
      stage.appendChild(pre);
    } else if (kind === 'image') {
      const img = document.createElement('img');
      img.className = 'peek__image';
      img.src = url;
      img.alt = title || '';
      stage.appendChild(img);
    } else {
      // PDF and text are shown in a sandboxed frame: even our own address
      // counts as foreign content here.
      const frame = document.createElement('iframe');
      frame.className = 'peek__frame';
      frame.src = url;
      frame.setAttribute('sandbox', '');
      frame.title = title || '';
      stage.appendChild(frame);
    }
    peek.hidden = false;
  }

  document.addEventListener('click', (event) => {
    const button = event.target.closest('[data-peek-url]');
    if (button) {
      openPeek({ url: button.dataset.peekUrl, kind: button.dataset.peekKind, title: button.dataset.peekTitle });
      return;
    }
    if (event.target.closest('[data-peek-close]') || event.target === peek || event.target.matches('[data-peek-stage]')) {
      closePeek();
    }

    // Outreach: a sequence email preview is exactly what will go out: with
    // variables filled in, the signature and the unsubscribe line. It takes
    // what is typed in the form now, not what is saved: you want to see
    // the email before deciding whether to keep the edit.
    const preview = event.target.closest('[data-preview]');
    if (preview) {
      const typed = new URLSearchParams(new FormData(preview.closest('form')));
      typed.set('variant', preview.dataset.previewVariant || 'a');
      fetch(preview.dataset.preview, { method: 'POST', credentials: 'same-origin', body: typed })
        .then((r) => (r.ok ? r.json() : null))
        .then((data) => {
          if (!data) return;
          // What the email lacks goes in the first line: with a gap it
          // will not go to this recipient, and this is the place to learn that.
          const notes = [];
          if (data.missing) notes.push((words.outreach_gap || '') + ' ' + data.missing);
          if (data.note) notes.push(data.note);
          const whom = data.email || data.domain;
          openPeek({
            title: data.subject + (whom ? '  →  ' + whom : ''),
            text: (notes.length ? notes.join('\n') + '\n\n' : '') + data.body,
          });
        });
    }
  });

  // Outreach: a file with a recipient list is read right here and goes into the field:
  // the server gets the same text as when pasted by hand, and the person
  // sees what exactly they are about to add. A Russian Excel spreadsheet
  // is often saved in the old encoding too: if the file does not read as UTF-8,
  // we read it as Windows-1251.
  document.addEventListener('change', (event) => {
    const holder = event.target.closest('[data-leads-file]');
    if (!holder || event.target.type !== 'file') return;
    const file = event.target.files[0];
    const list = $('[data-leads-list]', holder.closest('[data-leads]'));
    if (!file || !list) return;
    file.arrayBuffer().then((bytes) => {
      let text;
      try {
        text = new TextDecoder('utf-8', { fatal: true }).decode(bytes);
      } catch (error) {
        text = new TextDecoder('windows-1251').decode(bytes);
      }
      list.value = text;
      list.focus();
    });
  });

  // ── Newsletters ───────────────────────────────────────────────────────
  //
  // An issue email is assembled from blocks. The server draws them itself and receives them
  // as one hidden field; the script adds, moves and removes blocks and
  // keeps that field in agreement with what is on screen. Next to it is the email
  // as the subscriber will get it: it updates as you type.

  function readBlocks(holder) {
    return $$('[data-block]', holder).map((block) => {
      const out = { kind: block.dataset.block };
      $$('[data-block-field]', block).forEach((field) => { out[field.dataset.blockField] = field.value; });
      return out;
    });
  }

  function syncBlocks(holder) {
    const value = $('[data-blocks-value]', holder);
    if (value) value.value = JSON.stringify(readBlocks(holder));
    const none = $('[data-blocks-none]', holder);
    if (none) none.hidden = !!$('[data-block]', holder);
  }

  // Segment tags: a chip under the field is marked while its tag is in the field.
  const tagsOf = (input) => input.value.split(/[\s,;]+/).map((tag) => tag.replace(/^#/, '').toLowerCase()).filter(Boolean);

  function paintTagChips(form) {
    const input = form && $('input[name="tags"]', form);
    if (!input) return;
    const tags = tagsOf(input);
    $$('[data-tag-put]', form).forEach((chip) => chip.classList.toggle('is-on', tags.includes(chip.dataset.tagPut)));
  }

  // A preview of what is typed now. An answer to an earlier request,
  // arriving late, does not overwrite the new one.
  let previewTimer = null;
  let previewTurn = 0;

  function refreshPreview(form) {
    const view = $('[data-issue-view]');
    if (!form || !view) return;
    const holder = $('[data-blocks]', form);
    if (holder) syncBlocks(holder);
    const mine = ++previewTurn;

    fetch('/mailings/preview', { method: 'POST', credentials: 'same-origin', body: new URLSearchParams(new FormData(form)) })
      .then((reply) => (reply.ok ? reply.json() : null))
      .then((data) => {
        if (!data || mine !== previewTurn) return;
        const frame = $('[data-issue-frame]', view);
        if (frame && frame.srcdoc !== data.html) frame.srcdoc = data.html;
        $('[data-issue-subject]', view).textContent = data.subject || words.mailing_untitled || '';
        $('[data-issue-to]', view).textContent = data.to || '';
        const audience = $('[data-issue-audience]');
        if (audience) audience.textContent = data.audience;
      })
      .catch(() => { /* the network blinked; the next keystroke will ask again */ });
  }

  const typedInIssue = (event) => {
    const form = event.target.closest && event.target.closest('[data-issue-form]');
    if (!form) return;
    if (event.target.name === 'tags') paintTagChips(form);
    // The blocks field is synced at once, since it is cheap; the email on the right waits until
    // the person finishes the word.
    const holder = event.target.closest('[data-blocks]');
    if (holder) syncBlocks(holder);
    clearTimeout(previewTimer);
    previewTimer = setTimeout(() => refreshPreview(form), 400);
  };
  document.addEventListener('input', typedInIssue);
  document.addEventListener('change', typedInIssue);

  // A block is blockDrag by its handle. The order changes on screen as the pointer
  // crosses the middle of a neighbour, so the place it will land is always visible;
  // the field and the email on the right follow when it is let go.
  let blockDrag = null;
  document.addEventListener('pointerdown', (event) => {
    const grip = event.target.closest('[data-block-grip]');
    if (!grip || event.button !== 0) return;
    const block = grip.closest('[data-block]');
    if (!block) return;
    event.preventDefault();
    try { grip.setPointerCapture(event.pointerId); } catch (_) { /* a pointer that is gone */ }
    blockDrag = { block, grip, list: block.parentElement };
    block.classList.add('is-dragging');
  });
  document.addEventListener('pointermove', (event) => {
    if (!blockDrag) return;
    const { block, list } = blockDrag;
    const others = [...list.children].filter((other) => other !== block);
    const after = others.find((other) => {
      const box = other.getBoundingClientRect();
      return event.clientY < box.top + box.height / 2;
    });
    if (after) {
      if (block.nextElementSibling !== after) after.before(block);
    } else if (list.lastElementChild !== block) {
      list.appendChild(block);
    }
  });
  const dropBlock = () => {
    if (!blockDrag) return;
    const { block } = blockDrag;
    block.classList.remove('is-dragging');
    blockDrag = null;
    const holder = block.closest('[data-blocks]');
    syncBlocks(holder);
    refreshPreview(holder.closest('form'));
  };
  document.addEventListener('pointerup', dropBlock);
  document.addEventListener('pointercancel', dropBlock);

  // Before the form is submitted, the blocks field is synced with the screen: the input
  // listener may not have caught up yet.
  document.addEventListener('submit', (event) => {
    const holder = event.target.matches && event.target.matches('[data-issue-form]') && $('[data-blocks]', event.target);
    if (holder) syncBlocks(holder);
  }, true);

  document.addEventListener('click', (event) => {
    // A new block, from a template the server drew.
    const add = event.target.closest('[data-block-add]');
    if (add) {
      const holder = add.closest('[data-blocks]');
      const template = $(`template[data-block-template="${add.dataset.blockAdd}"]`, holder);
      const list = $('[data-blocks-list]', holder);
      if (!template || !list) return;
      const block = template.content.firstElementChild.cloneNode(true);
      list.appendChild(block);
      syncBlocks(holder);
      const first = $('[data-block-field]', block);
      if (first) first.focus({ preventScroll: true });
      block.scrollIntoView({ block: 'nearest' });
      refreshPreview(holder.closest('form'));
      return;
    }

    const tool = event.target.closest('[data-block-up], [data-block-down], [data-block-drop]');
    if (tool) {
      const block = tool.closest('[data-block]');
      const holder = block.closest('[data-blocks]');
      const form = holder.closest('form');
      if (tool.hasAttribute('data-block-drop')) {
        // A removed block can be brought back: it may have held a whole text.
        const next = block.nextElementSibling;
        const list = block.parentElement;
        block.remove();
        showToast({
          text: words.mailing_block_dropped || '',
          act: words.undo_action || '',
          life: 8,
          onAct: () => {
            if (next && next.parentElement === list) next.before(block); else list.appendChild(block);
            syncBlocks(holder);
            refreshPreview(form);
          },
        });
      } else if (tool.hasAttribute('data-block-up') && block.previousElementSibling) {
        block.previousElementSibling.before(block);
      } else if (tool.hasAttribute('data-block-down') && block.nextElementSibling) {
        block.nextElementSibling.after(block);
      }
      syncBlocks(holder);
      refreshPreview(form);
      return;
    }

    // A tag from the list goes into the segment field and back.
    const put = event.target.closest('[data-tag-put]');
    if (put) {
      const form = put.closest('form');
      const input = form && $('input[name="tags"]', form);
      if (!input) return;
      const tags = tagsOf(input);
      const at = tags.indexOf(put.dataset.tagPut);
      if (at >= 0) tags.splice(at, 1); else tags.push(put.dataset.tagPut);
      input.value = tags.join(' ');
      input.dispatchEvent(new Event('input', { bubbles: true }));
      return;
    }

    // "Copy" takes the text of the nearest source: the subscription form
    // address, its markup for your own site.
    const copy = event.target.closest('[data-copy]');
    if (copy) {
      let scope = copy.parentElement;
      let source = null;
      while (scope && !(source = $('[data-copy-source]', scope))) scope = scope.parentElement;
      if (!source) return;
      const done = () => showToast({ text: copy.dataset.copied || '', life: 3 });
      // The clipboard is closed (an old browser, the tab not focused), so we select:
      // the person copies it themselves, and it is clear what exactly.
      const pick = () => {
        const range = document.createRange();
        range.selectNodeContents(source);
        const picked = window.getSelection();
        picked.removeAllRanges();
        picked.addRange(range);
      };
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(source.textContent).then(done).catch(pick);
      } else {
        pick();
      }
    }
  });

  // An email image: the file goes to the server, and its address goes into the field.
  document.addEventListener('change', (event) => {
    const holder = event.target.closest && event.target.closest('[data-media]');
    if (!holder || event.target.type !== 'file') return;
    const file = event.target.files[0];
    const block = holder.closest('[data-block]');
    const field = block && $('[data-block-field="url"]', block);
    if (!file || !field) return;

    const trouble = (text) => showToast({ text: text || words.picture_failed || '', icon: 'alert', tone: 'bad', life: 0 });
    const body = new FormData();
    body.append('file', file);
    holder.classList.add('is-busy');
    fetch('/mailings/media', { method: 'POST', credentials: 'same-origin', body })
      .then((reply) => reply.json())
      .then((data) => {
        if (!data.ok) { trouble(data.error); return; }
        field.value = data.url;
        field.dispatchEvent(new Event('input', { bubbles: true }));
      })
      .catch(() => trouble(''))
      .finally(() => {
        holder.classList.remove('is-busy');
        event.target.value = '';
      });
  });

  // An issue is going out: its numbers update by themselves. Only the left
  // part of the screen changes: the email on the right is the same, no need to redraw it.
  setInterval(() => {
    const issue = $('[data-issue-status="sending"]');
    if (!issue || document.hidden || $('dialog[open]')) return;
    const target = here();
    fetch(target, { credentials: 'same-origin', headers: PEEK })
      .then(readScreen)
      .then((screen) => {
        if (!screen || !screen.html || here() !== target) return;
        const doc = new DOMParser().parseFromString(screen.html, 'text/html');
        const fresh = $('[data-issue]', doc);
        const main = $('.issue__main', issue);
        const title = $('.topbar__title');
        if (!fresh || !main || !$('.issue__main', fresh)) return;
        main.replaceWith($('.issue__main', fresh));
        issue.dataset.issueStatus = fresh.dataset.issueStatus;
        if (title && $('.topbar__title', doc)) title.replaceWith($('.topbar__title', doc));
      })
      .catch(() => { /* next time */ });
  }, 4000);

  const dressIssue = () => paintTagChips($('[data-issue-form]'));
  document.addEventListener('mailrust:screen', dressIssue);
  dressIssue();

  // ── Analytics: numbers of a chart tick ────────────────────────────────
  //
  // Under the chart drawing there is one line. While nothing is selected, it shows the peak;
  // hover over a tick or touch it, and it shows that tick's numbers.
  // The handlers hang on the document: the screen arrives as markup and
  // gets replaced, and the charts in it are new each time.

  function readSlot(slot) {
    const plot = slot.closest('[data-plot]');
    const read = plot && $('[data-plot-read]', plot);
    if (!read) return;
    $$('.plot__slot.is-on', plot).forEach((other) => other.classList.remove('is-on'));
    slot.classList.add('is-on');
    read.textContent = slot.dataset.read;
  }

  function restPlot(plot) {
    const read = $('[data-plot-read]', plot);
    $$('.plot__slot.is-on', plot).forEach((slot) => slot.classList.remove('is-on'));
    if (read) read.textContent = read.dataset.rest;
  }

  document.addEventListener('pointerover', (event) => {
    const slot = event.target.closest && event.target.closest('.plot__slot');
    if (slot) readSlot(slot);
  });

  // The mouse left the drawing, so the line returns to the peak. A finger "leaves"
  // the drawing as soon as it is lifted: the numbers then stay until another place
  // is touched.
  document.addEventListener('pointerout', (event) => {
    if (event.pointerType !== 'mouse') return;
    const art = event.target.closest && event.target.closest('.plot__art');
    const next = event.relatedTarget;
    if (art && !(next && art.contains(next))) restPlot(art.closest('[data-plot]'));
  });

  document.addEventListener('pointerdown', (event) => {
    if (event.pointerType === 'mouse') return;
    const art = event.target.closest && event.target.closest('.plot__art');
    $$('[data-plot]').forEach((plot) => {
      if (!art || !plot.contains(art)) restPlot(plot);
    });
  });

  // ── New mail ──────────────────────────────────────────────────────────
  //
  // We ask the server every half minute: that is enough, and keeping
  // a connection open for one number is wasteful. New mail arrived, so
  // the list updates by itself, without waiting for a page reload.

  let lastSeen = Math.floor(Date.now() / 1000);
  // The number of the last line from teammates (shared mailbox) the page
  // has heard. Until it exists, the server only names the number to start
  // listening from: what was said before the page opened is not addressed to it.
  let teamHeard = null;
  // The tab title without the counter: "(3)" gets prepended to it.
  let baseTitle = document.title;

  // While a mouse button or a finger is pressed, what is under it is not replaced.
  // A click is a press and a release in one and the same place; replace
  // the list between them and the browser will not count the click: the person pressed
  // the flag of the second message just as the answer for the first redrew the rows.
  // The replacement waits for the release, and a moment more so the click can fire.
  let pressedAt = 0;
  const waiting = [];

  const settle = () => {
    pressedAt = 0;
    if (waiting.length) setTimeout(() => waiting.splice(0).forEach((run) => run()), 0);
  };

  document.addEventListener('pointerdown', () => { pressedAt = Date.now(); }, true);
  document.addEventListener('pointerup', settle, true);
  document.addEventListener('pointercancel', settle, true);

  function calmly(run) {
    const held = pressedAt ? Date.now() - pressedAt : -1;
    // A press longer than a second is no longer a click (or it was released outside the window, and
    // we never learned about it): no point waiting for it.
    if (held < 0 || held > 1000) { run(); return; }
    waiting.push(run);
    setTimeout(() => { if (waiting.includes(run)) settle(); }, 1000 - held);
  }

  // The list and everything that counts messages, anew from the server, in place.
  function refreshList() {
    if (!onMail()) return;
    // While something is checked or a menu is open, we do not touch it: replacing the list
    // would reset the selection under the hand.
    if (checks().some((c) => c.checked) || $$(popSelector).some((p) => p.open)) return;

    // The list address, not the page address: the page address also holds the open
    // message, and the server would build it anew on every update.
    const list = app.dataset.here || (location.pathname + location.search);
    fetch(list, { credentials: 'same-origin', headers: PEEK })
      .then((r) => (r.ok ? r.text() : null))
      .then((html) => calmly(() => {
        // While we waited for the answer, the person may have gone to another folder, or started
        // checking messages.
        if (!html || !onMail() || (app.dataset.here || list) !== list) return;
        if (checks().some((c) => c.checked) || $$(popSelector).some((p) => p.open)) return;
        const page = new DOMParser().parseFromString(html, 'text/html');
        // The tail of the strip too: with a new message come "mark all
        // as read" and the next page.
        ['[data-list]', '.topbar__title', '.rail__scroll', '.status', '.strip__tail'].forEach((selector) => {
          const fresh = $(selector, page);
          const old = $(selector);
          if (!fresh || !old) return;
          const top = old.scrollTop;
          old.replaceWith(fresh);
          fresh.scrollTop = top;
        });
        const open = reader();
        if (open) markOpen(open.dataset.message);
      }))
      .catch(() => {});
  }

  if (app) setInterval(() => {
    if (document.hidden || !onMail()) return;
    fetch('/news?after=' + lastSeen + (teamHeard === null ? '' : '&said=' + teamHeard), { credentials: 'same-origin' })
      .then((r) => (r.ok ? r.json() : null))
      .then((data) => {
        if (!data) return;
        lastSeen = data.now;
        if (typeof data.said === 'number') teamHeard = data.said;
        document.title = data.unread > 0 ? `(${data.unread}) ${baseTitle}` : baseTitle;
        // We update the list on any message that appeared in the index, but
        // notify only about fresh ones: a moved archive is "new" too, but
        // there is no reason to pop up with it.
        const loud = data.fresh || [];
        if (data.changed || loud.length) refreshList();
        const loudly = 'Notification' in window && Notification.permission === 'granted';
        // Shared mailbox: a message was assigned to me, I was called into a discussion.
        // As a toast on the page, since it shows even without notification
        // permission; whoever allowed notifications also gets one: the tab
        // might not have been in view.
        (data.team || []).forEach((one) => {
          const what = words[one.word];
          if (!what) return;
          const subject = one.subject || words.no_subject || '';
          showToast({ text: `${what}: ${subject}`, icon: 'user', life: 12 });
          if (loudly) new Notification(what, { body: subject, tag: 'mailrust-team-' + one.id });
        });
        if (!loud.length || !loudly) return;

        // One message: we show from whom and what about. Several: one
        // notification for all of them: a burst of popups only annoys.
        if (data.fresh.length === 1) {
          const one = data.fresh[0];
          new Notification(one.sender, { body: one.subject, tag: 'mailrust-' + one.id });
        } else {
          new Notification((words.notify_many || '{n}').replace('{n}', data.fresh.length), { tag: 'mailrust-batch' });
        }
      })
      .catch(() => {});
  }, 30000);

  // ── Shared mailbox: who is replying now ──────────────────────────────
  //
  // Several people reply from a shared address, and two can easily take on
  // one message at once. Every ten seconds the reply editor tells the server
  // "I am writing"; an open message of a shared mailbox asks at the same pace
  // whether anyone is writing, and says so in a line above the
  // conversation. The server remembers the replier for half a minute: close the tab and
  // you disappear by yourself.
  let teamSaid = '';

  function teamTick() {
    const open = reader();
    const box = open && open.dataset.kind === 'letter' ? $('[data-presence]', open) : null;
    const id = box ? box.dataset.presence : '';
    const writing = box && $('[data-reply-slot] [data-composer]', open) ? id : '';
    // A hidden tab does not ask about others, but it does say "I am replying":
    // the person went to check a price in another tab while the reply is open.
    if (document.hidden && !writing && !teamSaid) return;
    const say = (letter, body) => fetch(`/message/${letter}/presence`, {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
      body,
    });
    // Stopped writing: closed the reply, sent it, left the message.
    if (teamSaid && teamSaid !== writing) {
      say(teamSaid, 'state=off').catch(() => {});
      teamSaid = '';
    }
    if (!box) return;
    if (writing) teamSaid = writing;
    (writing ? say(id, 'state=on') : fetch(`/message/${id}/presence`, { credentials: 'same-origin' }))
      .then((r) => (r.ok ? r.json() : null))
      .then((data) => {
        if (!data || !box.isConnected) return;
        const names = data.replying || [];
        const text = $('.notice__text', box);
        if (text && names.length) {
          text.textContent = (names.length > 1 ? words.team_replying_many : words.team_replying_one).replace('{name}', names.join(', '));
        }
        box.hidden = !names.length;
      })
      .catch(() => {});
  }

  if (app) {
    setInterval(teamTick, 10000);
    document.addEventListener('mailrust:reader', teamTick);
    document.addEventListener('mailrust:screen', teamTick);
    teamTick();
  }

  // ═══ Navigation without a reload ══════════════════════════════════════
  //
  // The side panel, the header, the styles and this script are shared by all screens.
  // A normal link navigation throws them away and builds them again: a request,
  // parsing the markup, the styles, the script: half a second to change
  // one column. Here the screen arrives as markup and takes the place of the
  // previous one, and it is requested when the cursor has only lingered on the
  // link: by the click the answer is already in hand.
  //
  // Actions (a form with `data-live`) go the same way: a message is flagged or
  // removed, a contact saved, and the screen stays where it was, the list
  // does not jump anywhere.
  //
  // Without the script all of these are plain links and forms. They are also the fallback:
  // if the wrong answer came, the page loads in full, as before.

  // Screens with the shared shell.
  const SCREENS = ['/mail', '/today', '/calendar', '/contacts', '/tasks', '/subscriptions', '/settings', '/outreach', '/delivery',
    '/mailings', '/mailings/issue', '/admin', '/analytics', '/agents', '/licenses'];
  // What scrolls on screen: wherever it stood, it will return there.
  const SCROLLERS = ['[data-list]', '[data-book]', '.page', '.week__list'];

  function screenUrl(href) {
    let url;
    try { url = new URL(href, location.href); } catch (e) { return null; }
    return url.origin === location.origin && SCREENS.includes(url.pathname) ? url : null;
  }

  const here = () => location.pathname + location.search;

  // Screens requested in advance: address to when and what. We keep them for seconds:
  // the message list gets stale quickly.
  const screens = new Map();
  const SCREEN_TTL = 8000;

  // Screens already visited, for the "back" step: it shows the screen
  // at once, as it was, the way the browser itself does, and the message list
  // is checked against the server afterwards. After any action this memory
  // is wiped: showing a removed message, even for a moment, is not allowed.
  const visited = new Map();
  const VISITED_MAX = 12;

  function remember(address, screen) {
    visited.delete(address);
    visited.set(address, screen);
    if (visited.size > VISITED_MAX) visited.delete(visited.keys().next().value);
  }

  function readScreen(reply) {
    const type = reply.headers.get('content-type') || '';
    const url = new URL(reply.url);
    const where = url.pathname + url.search;
    // Not a screen: sign-in (the session ended), an error, a file: these cannot be replaced.
    if (!reply.ok || !type.includes('text/html') || !SCREENS.includes(url.pathname)) {
      return { url: where, html: null, ok: reply.ok };
    }
    return reply.text().then((html) => ({ url: where, html, ok: true }));
  }

  function loadScreen(href) {
    const hit = screens.get(href);
    if (hit && Date.now() - hit.at < SCREEN_TTL) return hit.promise;
    const promise = fetch(href, { credentials: 'same-origin', headers: PEEK })
      .then(readScreen)
      .catch(() => null);
    screens.set(href, { at: Date.now(), promise });
    return promise;
  }

  function spots() {
    const out = {};
    SCROLLERS.forEach((selector) => {
      const el = $(selector, app);
      if (el && el.scrollTop) out[selector] = el.scrollTop;
    });
    return out;
  }

  function putSpots(saved) {
    Object.keys(saved || {}).forEach((selector) => {
      const el = $(selector, app);
      if (el) el.scrollTop = saved[selector];
    });
  }

  // Where each screen stood: "back" returns not only the screen but also
  // the place on it. `current` is the address of what is on screen now: when
  // the browser reports a history step, the address bar is already new.
  const places = new Map();
  let current = here();

  function pushUrl(url) {
    history.pushState({}, '', url);
    current = here();
  }

  // Puts a screen in place of the previous one. `keep` means the same screen after
  // an action: what was scrolled and checked stays as it was. `hold` is
  // a message panel the action did not touch: it moves over as is,
  // together with everything typed in the editor. `place` is where to scroll.
  // Result toasts from the incoming markup go into the stack. `fresh` means they
  // replace the previous ones; otherwise they stand next to them.
  function takeNotes(doc, fresh) {
    const notes = $$('.toast', $('[data-toast-stack]', doc) || document.createElement('div'));
    if (!notes.length || !toastStack) return;
    if (fresh) {
      toastClocks.clear();
      toastStack.replaceChildren(...notes);
    } else {
      toastStack.append(...notes);
    }
    notes.forEach(armToast);
  }

  function paintScreen(screen, { keep = false, hold = null, place = null } = {}) {
    if (!screen || !screen.html) return false;
    const doc = new DOMParser().parseFromString(screen.html, 'text/html');
    const fresh = $('[data-app]', doc);
    const theirs = $('script[src*="/assets/app.js"]', doc);
    const mine = $('script[src*="/assets/app.js"]');
    // Another language or a new build: the dialog words and this script itself live
    // outside the screen and are not updated by replacement: a real load is needed.
    if (!fresh || doc.documentElement.lang !== root.lang
        || (theirs && mine && theirs.getAttribute('src') !== mine.getAttribute('src'))) return false;

    if (!hold) flushDraft();
    closePeek();
    const rail = $('.rail__scroll', app);
    const railTop = rail ? rail.scrollTop : 0;
    const stay = keep ? spots() : place;
    const picked = keep ? checks().filter((c) => c.checked).map((c) => c.value) : [];

    baseTitle = doc.title;
    document.title = doc.title;
    // The look is as the server decided: it comes from a cookie, which a
    // neighbouring tab could have changed.
    Array.from(doc.documentElement.attributes).forEach((a) => {
      if (a.name.startsWith('data-')) root.setAttribute(a.name, a.value);
    });

    Array.from(app.attributes).forEach((a) => { if (!fresh.hasAttribute(a.name)) app.removeAttribute(a.name); });
    Array.from(fresh.attributes).forEach((a) => app.setAttribute(a.name, a.value));

    // A panel that stays is not taken off the screen at all: everything new
    // goes in front of it. A message frame taken off and put back is reloaded
    // by the browser, and the editor loses the cursor.
    const came = Array.from(fresh.children).filter((child) => !(hold && child.matches(READER)));
    Array.from(app.children).forEach((child) => { if (child !== hold) child.remove(); });
    if (hold) {
      hold.before(...came);
      app.classList.add('is-reading');
      markOpen(hold.dataset.message);
    } else {
      app.append(...came);
    }

    // New result toasts replace the previous ones; with no new ones, the previous ones
    // live out their lifetime: "undo" does not vanish on going to a neighbouring
    // folder.
    takeNotes(doc, true);

    const railNow = $('.rail__scroll', app);
    if (railNow) railNow.scrollTop = railTop;
    putSpots(stay);
    picked.forEach((id) => {
      const box = $(`[data-row-check][value="${id}"]`, app);
      if (box) box.checked = true;
    });
    return true;
  }

  // Everything to do with a screen that has taken its place, and with
  // the very first one, which came as a page. `focus` is whether to put the cursor into
  // the message panel: not into one moved over as is, the person is busy with something else.
  function afterScreen({ focus = true } = {}) {
    app.classList.remove('is-going');
    refreshPicked();
    fitSearchHint();
    bindLooks();
    bindNotify();
    bindKeys();
    afterReader(focus);
    seeOpenLetter();
    // Inbox tabs on a narrow screen scroll: the open one must be
    // visible, not standing past the edge.
    const tabs = $('.tabs--kinds', app);
    const tab = tabs && $('.tab.is-on', tabs);
    if (tab && tabs.scrollWidth > tabs.clientWidth) {
      const at = tab.getBoundingClientRect().left - tabs.getBoundingClientRect().left + tabs.scrollLeft;
      tabs.scrollLeft = Math.max(0, at - (tabs.clientWidth - tab.offsetWidth) / 2);
    }
    if (tabs) shadeTabs(tabs);
    document.dispatchEvent(new CustomEvent('mailrust:screen'));
  }

  // There are more tabs beyond the edge of the row, so the edge fades: otherwise it is unclear that the row
  // scrolls, or that "Notifications" exist at all.
  function shadeTabs(tabs) {
    const more = [];
    if (tabs.scrollLeft > 1) more.push('start');
    if (tabs.scrollLeft + tabs.clientWidth < tabs.scrollWidth - 1) more.push('end');
    tabs.dataset.more = more.join(' ');
  }

  document.addEventListener('scroll', (event) => {
    const tabs = event.target;
    if (tabs.matches && tabs.matches('.tabs--kinds')) shadeTabs(tabs);
  }, { capture: true, passive: true });

  window.addEventListener('resize', () => {
    const tabs = $('.tabs--kinds');
    if (tabs) shadeTabs(tabs);
  });

  // The number of the last navigation or action: an answer to an earlier one, arriving late,
  // no longer touches the screen. And the action queue: actions go to the server one
  // at a time, and a navigation waits until all are gone, otherwise the screen would arrive
  // as it was before the action.
  let turn = 0;
  let queue = Promise.resolve();

  // On a click the panel item lights up at once, without waiting for the answer. If
  // the answer is delayed, a bar runs under the header: it shows the press was
  // accepted.
  function going(url) {
    const target = url.pathname + url.search;
    const items = $$('.nav__item', app);
    // Only if we are going to the panel item itself: list tabs and pages
    // do not change the item, and there is no reason to dim it while waiting for the answer.
    if (items.some((item) => item.getAttribute('href') === target)) {
      items.forEach((item) => item.classList.toggle('is-on', item.getAttribute('href') === target));
    }
    app.classList.add('is-going');
  }

  // Navigating to a screen. `push` means a new history entry (a link click);
  // without it, a history step, and then the screen returns to its previous place.
  function visit(href, { push = true } = {}) {
    const url = screenUrl(href);
    if (!url || !app) { location.href = href; return Promise.resolve(false); }

    const target = url.pathname + url.search;
    const mine = ++turn;
    going(url);
    // The place of the leaving screen is remembered now, while it is still in place.
    places.set(current, spots());

    // A history step takes the screen from memory if it is there.
    const known = push ? null : visited.get(target);
    const ready = known ? Promise.resolve(known) : queue.then(() => loadScreen(target));

    return ready.then((screen) => calmly(() => {
      if (mine !== turn) return;
      // The markup is good for one use: its nodes are about to move onto the screen.
      screens.delete(target);
      if (!paintScreen(screen, { place: push ? null : places.get(target) })) {
        // Replacing failed, so we load the old way. A history step has already
        // changed the address, so re-reading the page is enough there.
        if (push) location.href = href; else location.reload();
        return;
      }
      // The editor is not put into memory: opening it creates a draft, and
      // showing it a second time "as it was" means losing what was typed.
      if (!url.searchParams.has('compose')) remember(target, screen);

      // A click on a link to this same screen refreshes it rather than creating a
      // second identical entry in history.
      const final = cleanUrl(screen.url) + url.hash;
      if (push && final !== here() + location.hash) pushUrl(final);
      else if (final !== here() + location.hash) history.replaceState(history.state, '', final);
      current = here();
      afterScreen();
      // A screen from memory may be stale, so the message list is checked against the server.
      if (known) refreshList();

      // An anchor: settings open their section themselves, the rest only need
      // scrolling to the place.
      const anchor = url.hash && document.getElementById(decodeURIComponent(url.hash.slice(1)));
      if (anchor && !$('[data-spy]', app)) anchor.scrollIntoView({ block: 'start' });
    }));
  }

  // ── Links ─────────────────────────────────────────────────────────────

  // A link that can be followed without a reload: it leads to a screen and
  // asks for nothing special (new tab, download).
  function screenLink(node) {
    const link = node && node.closest && node.closest('a[href]');
    if (!link || !app || link.target || link.hasAttribute('download') || link.hasAttribute('data-reload')) return null;
    // An anchor link leads nowhere: it is a button drawn as a link.
    if (link.getAttribute('href').startsWith('#')) return null;
    const url = screenUrl(link.href);
    if (!url) return null;
    // An anchor on this same screen is the browser's business (the settings contents).
    if (url.pathname === location.pathname && url.search === location.search && url.hash) return null;
    return { link, url };
  }

  if (app) {
    // A normal click on a link to a screen. It comes after the mail handler:
    // the message and the editor on the mail screen open by a short path, and
    // such a click arrives here already cancelled.
    document.addEventListener('click', (event) => {
      if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
      const hit = screenLink(event.target);
      if (!hit) return;
      event.preventDefault();
      closePops();
      visit(hit.url.pathname + hit.url.search + hit.url.hash);
    });

    // A prefetch request. Not on any cursor touch (that way everything lying on the way to
    // the needed row got requested), but when the
    // cursor lingered or the button is already pressed: between the press and the
    // release a tenth of a second passes, and that is enough for the answer.
    const warm = (node) => {
      const row = node.closest && node.closest('[data-row-link]');
      if (row && onMail()) { prefetch(row.getAttribute('href')); return; }
      const hit = screenLink(node);
      if (!hit) return;
      const target = hit.url.pathname + hit.url.search;
      // The editor is not prepared in advance: opening it creates a draft. Nor is
      // the screen we are already on: after a navigation the cursor rests
      // on the item just pressed, and it would be requested a second time.
      if (target === here() || hit.link.hasAttribute('data-compose') || hit.url.searchParams.has('compose')) return;
      loadScreen(target);
    };

    let lingering = null;
    let lingerTimer = null;
    document.addEventListener('mouseover', (event) => {
      const link = event.target.closest && event.target.closest('a[href]');
      if (link === lingering) return;
      lingering = link;
      clearTimeout(lingerTimer);
      if (link) lingerTimer = setTimeout(() => warm(link), 60);
    });
    document.addEventListener('mousedown', (event) => { if (event.button === 0) warm(event.target); });
    document.addEventListener('touchstart', (event) => warm(event.target), { passive: true });
    // From the keyboard people move through the list slowly: the focused row is ready at once.
    document.addEventListener('focusin', (event) => {
      const row = event.target.closest && event.target.closest('[data-row-link]');
      if (row && onMail()) prefetch(row.getAttribute('href'));
    });

    // The "back" and "forward" buttons. Only the message in the panel changed:
    // the short path, as on a click; the screen or the list changed: the screen
    // arrives anew and returns to its previous place.
    window.addEventListener('popstate', () => {
      const url = new URL(location.href);
      if (!SCREENS.includes(url.pathname)) { location.reload(); return; }
      // The same screen, only the anchor changed (the settings contents):
      // the browser handles the scrolling, there is nothing to request.
      if (here() === current) return;
      places.set(current, spots());

      if (onMail() && url.pathname === '/mail' && sameList(url)) {
        current = here();
        if (url.searchParams.get('id') || url.searchParams.get('compose')) showPanel(here(), false);
        else closeReader(null, false);
        return;
      }
      visit(here() + location.hash, { push: false });
    });
  }

  // Whether the address has the same message list as the one on screen now. What exactly
  // is open in the panel does not change the list.
  const PANEL_WORDS = ['id', 'compose', 'images', 'plain', 'rcpt', 'error', 'partial'];

  function listKey(raw) {
    const url = new URL(raw, location.href);
    PANEL_WORDS.concat(NOTES).forEach((key) => url.searchParams.delete(key));
    url.searchParams.sort();
    return url.pathname + '?' + url.searchParams.toString();
  }

  function sameList(url) {
    return !!app.dataset.here && listKey(url.href) === listKey(app.dataset.here);
  }

  // ── Actions ───────────────────────────────────────────────────────────

  // Actions after which the message leaves the list: we remove the row
  // at once, without waiting for the server. And those that only mark the open
  // message: after them it stays open.
  const GONE = ['archive', 'trash', 'spam', 'not-spam', 'inbox', 'purge', 'snooze', 'unsnooze', 'move', 'drop-drafts'];
  const STAYS = ['flag', 'unflag', 'label', 'unlabel', 'read', 'assign', 'unassign'];

  // Whom the action concerns: one message from a quick button in the row, otherwise
  // the checked ones (or the message whose panel this is).
  function targetsOf(action, data) {
    const one = new URL(action, location.href).searchParams.get('one');
    return one ? [one] : data.getAll('id').map(String);
  }

  function rowOf(id) {
    const box = $(`[data-row-check][value="${id}"]`, app);
    return (box && box.closest('.row, .book__item')) || $(`.row[data-row="${id}"]`, app);
  }

  // Shows the result before the server answers: the flag lights up, a removed
  // row disappears. Returns how to undo everything if the server
  // never answered. A mistake here is not scary: the screen from the server comes
  // next, and it is the truth.
  // Forms of actions on messages: the strip above the list, the open
  // message's strip, and those the script builds itself (gesture, drag).
  const MAIL_ACTS = '#bulk, #letter-tools, [data-mail-act]';

  function foresee(form, action, data) {
    if (!form.matches(MAIL_ACTS)) return null;
    const what = String(data.get('action') || '');
    const rows = targetsOf(action, data).map(rowOf).filter(Boolean);
    if (!rows.length) return null;

    if (what === 'flag' || what === 'unflag') {
      rows.forEach((row) => row.classList.toggle('is-flagged', what === 'flag'));
      return () => rows.forEach((row) => row.classList.toggle('is-flagged', what !== 'flag'));
    }
    if (what === 'read' || what === 'unread') {
      const was = rows.map((row) => row.classList.contains('is-unread'));
      rows.forEach((row) => row.classList.toggle('is-unread', what === 'unread'));
      return () => rows.forEach((row, at) => row.classList.toggle('is-unread', was[at]));
    }
    const path = new URL(action, location.href).pathname;
    if (GONE.includes(what) || path === '/contacts/delete' || path === '/contacts/shared/delete'
        || (path === '/messages/mute' && data.get('mode') !== 'off')) {
      rows.forEach((row) => row.classList.add('is-going'));
      return () => rows.forEach((row) => row.classList.remove('is-going'));
    }
    return null;
  }

  // Whether to leave the message panel as is. Only the editor's own form touches
  // the editor. An open message stays if the action did not
  // concern it, or only marked it.
  function holds(form, action, data, open) {
    if (!open) return false;
    const inside = open.contains(form);
    if (open.dataset.kind !== 'letter' || !form.matches(MAIL_ACTS)) return !inside;
    const mine = targetsOf(action, data).includes(open.dataset.message);
    return !mine || STAYS.includes(String(data.get('action') || ''));
  }

  function sendForm(form, button) {
    // The address comes from the markup, not from the form property: the actions form has
    // fields named `action`, and the `form.action` property returns them instead of the address.
    const action = button && button.hasAttribute('formaction')
      ? button.getAttribute('formaction')
      : (form.getAttribute('action') || here());
    let data;
    try { data = new FormData(form, button || undefined); } catch (e) {
      // An old browser cannot do "the form together with the pressed button".
      data = new FormData(form);
      if (button && button.name) data.append(button.name, button.value);
    }

    // Search and filtering are a navigation, only the form builds the address.
    const method = ((button && button.getAttribute('formmethod')) || form.getAttribute('method') || 'get').toLowerCase();
    if (method === 'get') {
      const url = new URL(action, location.href);
      url.search = new URLSearchParams(data).toString();
      visit(url.pathname + url.search);
      return;
    }

    // A button may ask for its own kind of submission: "delete draft" stands
    // in a form with files but goes as a plain form.
    const enctype = (button && button.getAttribute('formenctype')) || form.getAttribute('enctype') || '';
    let body = data;
    if (!enctype.includes('multipart')) {
      // Files have no place in a plain form: only their names would remain.
      body = new URLSearchParams();
      data.forEach((value, key) => body.append(key, typeof value === 'string' ? value : value.name));
    }
    const open = reader();
    const hold = holds(form, action, data, open) ? open : null;
    // The open message was marked without being removed: the panel will move over as is, and
    // the buttons in it will show the old state, so they will need refreshing.
    // The same after "undo": which messages it brought back only the server
    // knows, and the label or assignment on the open message is no longer current.
    const undoing = new URL(action, location.href).pathname === '/messages/undo';
    const stale = !!hold && hold.dataset.kind === 'letter' && (undoing || targetsOf(action, data).includes(hold.dataset.message));
    const undo = foresee(form, action, data);
    const mine = ++turn;
    // Everything prefetched or remembered is no longer true after an action.
    screens.clear();
    cache.clear();
    visited.clear();

    // The server did not answer or refused: we bring back what we showed
    // in advance and say so: a silent refusal looks like "I pressed,
    // and it does not work".
    const lost = () => {
      if (undo) undo();
      app.classList.remove('is-going');
      showToast({ text: words.net_failed, icon: 'alert', tone: 'bad', life: 0 });
    };

    const arrived = (screen) => calmly(() => {
      screens.clear();
      cache.clear();
      if (!screen.ok) { lost(); return; }
      // Another action went out after it, or the person is already on another screen:
      // the screen will draw that answer, this one is late. But its "undo" does not
      // vanish: the toast joins the stack next to the others.
      if (mine !== turn) {
        if (screen.html) takeNotes(new DOMParser().parseFromString(screen.html, 'text/html'), false);
        return;
      }
      const same = screenUrl(screen.url) && screenUrl(screen.url).pathname === location.pathname;
      const kept = hold && hold.isConnected ? hold : null;
      if (!paintScreen(screen, { keep: !!same, hold: kept })) {
        location.href = cleanUrl(screen.url);
        return;
      }
      // The panel stayed, so its address stays; otherwise the address is where
      // the server led. An action creates no new history entry.
      if (!kept && cleanUrl(screen.url) !== here()) history.replaceState(history.state, '', cleanUrl(screen.url));
      current = here();
      afterScreen({ focus: !kept });
      // A panel with a reply being typed is left alone: by redrawing it we
      // would open the reply anew, empty.
      if (kept && stale && !$('[data-composer]', kept)) openHref(here(), false);
    });

    queue = queue
      .then(() => fetch(action, { method: 'POST', credentials: 'same-origin', headers: PEEK, body }))
      .then(readScreen)
      .then(arrived, lost)
      // The queue must not stall because of one action: the next one has to go out.
      .catch((error) => { console.error(error); });
  }

  // An action on messages started not by a button: by a gesture or
  // a drag. We build the same form a button would submit,
  // and it goes the same way, with everything attached to it: the row
  // disappears at once, the list stays in place, an "undo" arrives.
  function sendLetters(url, ids, fields) {
    if (!app || !ids.length) return;
    const form = document.createElement('form');
    form.method = 'post';
    form.action = url;
    form.hidden = true;
    form.setAttribute('data-live', '');
    form.setAttribute('data-mail-act', '');
    const put = (name, value) => {
      const input = document.createElement('input');
      input.type = 'hidden';
      input.name = name;
      input.value = value;
      form.append(input);
    };
    ids.forEach((id) => put('id', id));
    put('back', app.dataset.here || here());
    Object.keys(fields).forEach((name) => put(name, fields[name]));
    app.append(form);
    form.requestSubmit();
    form.remove();
  }

  // Whether this list offers such an action: the archive has no "archive", and in
  // the trash "delete" means "erase for good" and asks first.
  const offered = (action) => !!$(`#bulk .strip__acts [name=action][value="${action}"]`);

  // ── Right-click menu ──────────────────────────────────────────────────
  //
  // A right click on a message row: everything that can be done with it, under
  // the cursor: reply, remove, snooze, mark, find the rest from
  // the same person. A click on a checked row gives a menu about all
  // checked ones. The items do the same as the buttons and go the same way.
  // With Shift or Ctrl the browser's own menu opens.

  let ctx = null;

  function closeCtx() {
    if (!ctx) return false;
    $$('.row.is-ctx').forEach((row) => row.classList.remove('is-ctx'));
    ctx.remove();
    ctx = null;
    return true;
  }

  function ctxItem(icon, text, run, danger = false) {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'pop__item' + (danger ? ' pop__item--danger' : '');
    button.setAttribute('role', 'menuitem');
    button.innerHTML = (icon ? iconMarkup(icon) : '') + '<span></span>';
    button.lastElementChild.textContent = text;
    button.addEventListener('click', () => { closeCtx(); run(); });
    return button;
  }

  // An item with its own list under it: snooze until..., label, folder.
  function ctxGroup(icon, text, items) {
    if (!items.length) return null;
    const group = document.createElement('details');
    group.className = 'ctx__group';
    const head = document.createElement('summary');
    head.className = 'pop__item';
    head.innerHTML = iconMarkup(icon) + '<span></span>' + iconMarkup('chevron-right', 'ctx__arrow');
    head.children[1].textContent = text;
    group.append(head, ...items);
    return group;
  }

  // Items the strip above the list keeps in its menus: snooze
  // times, labels, folders. We take them from there: there is no second list.
  function barChoices(action) {
    return $$(`#bulk .strip__acts [name=action][value="${action}"][data-detail-value]`).map((button) => ({
      detail: button.dataset.detailValue,
      text: button.textContent.trim(),
    }));
  }

  function openCtx(row, x, y) {
    closeCtx();
    closePops();
    const id = row.dataset.row;
    const picked = checks().filter((c) => c.checked).map((c) => c.value);
    const ids = picked.length > 1 && picked.includes(id) ? picked : [id];
    const many = ids.length > 1;
    const act = (action, detail = '') => () => sendLetters('/messages/action', ids, { action, detail });
    const link = $('[data-row-link]', row);

    const menu = document.createElement('div');
    menu.className = 'pop ctx';
    menu.setAttribute('role', 'menu');
    const add = (...nodes) => nodes.filter(Boolean).forEach((node) => menu.append(node));
    const sep = () => {
      // Two separators in a row and a separator at the start are not needed.
      if (!menu.lastElementChild || menu.lastElementChild.classList.contains('pop__sep')) return null;
      const line = document.createElement('div');
      line.className = 'pop__sep';
      return line;
    };

    if (many) {
      const caption = document.createElement('p');
      caption.className = 'pop__caption caps';
      caption.textContent = (words.drag_many || '{n}').replace('{n}', ids.length);
      add(caption);
    } else {
      add(
        ctxItem('reply', words.reply, () => showPanel(`/mail?compose=reply&id=${id}`)),
        ctxItem('reply-all', words.reply_all, () => showPanel(`/mail?compose=reply-all&id=${id}`)),
        ctxItem('forward', words.forward, () => showPanel(`/mail?compose=forward&id=${id}`)),
      );
    }

    add(sep());
    // Only what this list also offers as buttons: the archive has no
    // "archive", and in the trash "delete" means "erase for good": the
    // menu does not go there, there is a button with a question.
    if (offered('archive')) add(ctxItem('archive', words.swipe_archive, act('archive')));
    if (offered('inbox')) add(ctxItem('inbox', words.bulk_inbox, act('inbox')));
    if (offered('trash')) add(ctxItem('trash', words.swipe_trash, act('trash'), true));
    if (offered('spam')) add(ctxItem('spam', words.bulk_spam, act('spam')));

    add(sep());
    const unread = row.classList.contains('is-unread');
    const flagged = row.classList.contains('is-flagged');
    if (offered('read') && (many || unread)) add(ctxItem('mail-open', words.swipe_read, act('read')));
    if (offered('unread') && (many || !unread)) add(ctxItem('mail', words.swipe_unread, act('unread')));
    if (offered('flag')) {
      add(many || !flagged
        ? ctxItem('flag', words.swipe_flag, act('flag'))
        : ctxItem('flag', words.swipe_unflag, act('unflag')));
    }
    add(
      ctxGroup('clock', words.snooze, barChoices('snooze').map((c) => ctxItem('', c.text, act('snooze', c.detail)))),
      ctxGroup('tag', words.label_put, barChoices('label').map((c) => ctxItem('', c.text, act('label', c.detail)))),
      ctxGroup('move', words.move_to, barChoices('move').map((c) => ctxItem('', c.text, act('move', c.detail)))),
    );

    add(sep());
    if (offered('archive')) add(ctxItem('bell-off', words.mute, () => sendLetters('/messages/mute', ids, {})));
    if (!many && row.dataset.from) {
      add(ctxItem('search', words.ctx_from, () => visit('/mail?q=' + encodeURIComponent('from:' + row.dataset.from))));
    }
    if (!many && link) add(ctxItem('external', words.ctx_tab, () => window.open(link.href, '_blank', 'noopener')));

    // The position is at the cursor, but fully on screen.
    menu.style.setProperty('--x', `${x}px`);
    menu.style.setProperty('--y', `${y}px`);
    app.append(menu);
    const box = menu.getBoundingClientRect();
    if (box.right > window.innerWidth - 8) menu.style.setProperty('--x', `${Math.max(8, window.innerWidth - box.width - 8)}px`);
    if (box.bottom > window.innerHeight - 8) menu.style.setProperty('--y', `${Math.max(8, window.innerHeight - box.height - 8)}px`);
    row.classList.add('is-ctx');
    ctx = menu;
    const first = $('.pop__item', menu);
    if (first) first.focus({ preventScroll: true });
  }

  if (app) {
    document.addEventListener('contextmenu', (event) => {
      if (!event.target.closest) return;
      const row = onMail() && event.target.closest('[data-list] .row[data-letter]');
      // Outside a row, with Shift or Ctrl, on a file chip: the browser menu.
      if (!row || event.shiftKey || event.ctrlKey || event.target.closest('.chip--file')) { closeCtx(); return; }
      event.preventDefault();
      let x = event.clientX;
      let y = event.clientY;
      // From the keyboard (the menu key) there are no coordinates, so we place it at the row.
      if (!x && !y) {
        const box = row.getBoundingClientRect();
        x = box.left + 96;
        y = box.bottom - 4;
      }
      openCtx(row, x, y);
    });

    document.addEventListener('pointerdown', (event) => {
      if (ctx && !ctx.contains(event.target)) closeCtx();
    }, true);
    document.addEventListener('scroll', (event) => {
      if (ctx && !ctx.contains(event.target)) closeCtx();
    }, { capture: true, passive: true });
    window.addEventListener('resize', closeCtx);
    window.addEventListener('blur', closeCtx);
    document.addEventListener('mailrust:screen', closeCtx);

    // Arrows move through the items, as in the system's own menu.
    document.addEventListener('keydown', (event) => {
      if (!ctx || (event.key !== 'ArrowDown' && event.key !== 'ArrowUp')) return;
      const items = $$('.pop__item', ctx).filter((item) => item.offsetParent !== null);
      if (!items.length) return;
      event.preventDefault();
      event.stopPropagation();
      const now = items.indexOf(document.activeElement);
      const next = items[(now + (event.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length];
      next.focus({ preventScroll: true });
    }, true);
  }

  // ── Swipe gestures on a message row ───────────────────────────────────
  //
  // On a phone a message is removed not by a button but by a motion: swipe the row
  // and it is archived. What the gesture does in each direction the person chooses
  // in the settings; here is only the motion itself.

  let swipe = null;
  const SWIPE_SLOP = 10;       // this many pixels are still a finger tremor

  // What a gesture in this direction will do with this row. `null` means nothing: the gesture
  // is off or the action is not offered here.
  function swipeDeed(row, side) {
    const wish = root.dataset[side === 'right' ? 'swiperight' : 'swipeleft'] || 'none';
    if (wish === 'archive' && offered('archive')) return { action: 'archive', label: words.swipe_archive };
    if (wish === 'trash' && offered('trash')) return { action: 'trash', label: words.swipe_trash, tone: 'danger' };
    if (wish === 'snooze' && offered('snooze')) return { action: 'snooze', detail: 'tomorrow', label: words.swipe_snooze };
    if (wish === 'read' && offered('read')) {
      const unread = row.classList.contains('is-unread');
      return { action: unread ? 'read' : 'unread', label: unread ? words.swipe_read : words.swipe_unread };
    }
    if (wish === 'flag' && offered('flag')) {
      const on = row.classList.contains('is-flagged');
      return { action: on ? 'unflag' : 'flag', label: on ? words.swipe_unflag : words.swipe_flag };
    }
    return null;
  }

  function dressSwipe(row, side, deed) {
    row.classList.add('is-swiping');
    row.dataset.swipeSide = side;
    row.dataset.swipeLabel = deed ? deed.label : '';
    if (deed && deed.tone) row.dataset.swipeTone = deed.tone; else delete row.dataset.swipeTone;
  }

  function undressSwipe(row) {
    row.classList.remove('is-swiping', 'is-armed', 'is-settling');
    row.style.removeProperty('--dx');
    delete row.dataset.swipeSide;
    delete row.dataset.swipeLabel;
    delete row.dataset.swipeTone;
  }

  document.addEventListener('touchstart', (event) => {
    swipe = null;
    if (event.touches.length !== 1 || !onMail()) return;
    const row = event.target.closest && event.target.closest('[data-list] .row[data-letter]');
    if (!row || event.target.closest('.row__pick, .row__flag')) return;
    const touch = event.touches[0];
    // From the very edge of the screen starts the browser's own gesture, "back".
    if (touch.clientX < 20 || touch.clientX > window.innerWidth - 20) return;
    swipe = { row, x: touch.clientX, y: touch.clientY, side: '', deed: null, armed: false };
  }, { passive: true });

  document.addEventListener('touchmove', (event) => {
    if (!swipe) return;
    const touch = event.touches[0];
    const dx = touch.clientX - swipe.x;
    const dy = touch.clientY - swipe.y;

    if (!swipe.side) {
      // First find out what this is: the list being scrolled or the row being moved sideways.
      if (Math.abs(dy) > SWIPE_SLOP && Math.abs(dy) >= Math.abs(dx)) { swipe = null; return; }
      if (Math.abs(dx) < SWIPE_SLOP) return;
    }

    const side = dx > 0 ? 'right' : 'left';
    if (side !== swipe.side) {
      swipe.side = side;
      swipe.deed = swipeDeed(swipe.row, side);
      dressSwipe(swipe.row, side, swipe.deed);
    }

    // Towards a side with nothing to do, the row pulls reluctantly and not far.
    swipe.row.style.setProperty('--dx', (swipe.deed ? dx : dx / 5) + 'px');
    const armed = !!swipe.deed && Math.abs(dx) > Math.min(120, swipe.row.offsetWidth * 0.3);
    if (armed !== swipe.armed) {
      swipe.armed = armed;
      swipe.row.classList.toggle('is-armed', armed);
      // The threshold is passed: a short buzz, if the phone can do it (and if
      // the person has already touched the page: without that the browser will not allow the buzz).
      const touched = navigator.userActivation && navigator.userActivation.hasBeenActive;
      if (armed && touched && navigator.vibrate) navigator.vibrate(8);
    }
  }, { passive: true });

  const endSwipe = (cancelled) => {
    if (!swipe) return;
    const { row, deed, armed, side } = swipe;
    swipe = null;
    if (!row.classList.contains('is-swiping')) return;

    const act = armed && deed && !cancelled;
    // A removed message slides past the edge, otherwise it returns to its place.
    const away = act && GONE.includes(deed.action);
    row.classList.add('is-settling');
    row.style.setProperty('--dx', away ? (side === 'right' ? row.offsetWidth : -row.offsetWidth) + 'px' : '0px');
    setTimeout(() => {
      undressSwipe(row);
      if (act) sendLetters('/messages/action', [row.dataset.row], { action: deed.action, detail: deed.detail || '' });
    }, 180);
  };

  document.addEventListener('touchend', () => endSwipe(false));
  document.addEventListener('touchcancel', () => endSwipe(true));

  // ── Dragging messages ─────────────────────────────────────────────────
  //
  // A message is picked up with the mouse and dropped on a folder, label or inbox tab,
  // as in any mail client. Dragging a checked message moves all
  // checked ones. Where it can be dropped is marked in the markup (`data-drop`):
  // an action and a detail, for example `move:7` or `kind:news`.

  let dragged = null;
  let dragGhost = null;
  let dropMark = null;

  const markDrop = (target) => {
    if (dropMark === target) return;
    if (dropMark) dropMark.classList.remove('is-drop');
    dropMark = target;
    if (dropMark) dropMark.classList.add('is-drop');
  };

  document.addEventListener('dragstart', (event) => {
    const row = event.target.closest && event.target.closest('[data-list] .row[data-letter]');
    if (!row || !onMail() || !event.dataTransfer) return;
    // Messages are not dragged with a finger: there are gestures for that, and a long press
    // would otherwise break into a drag.
    if (window.matchMedia('(pointer: coarse)').matches) { event.preventDefault(); return; }

    const id = row.dataset.row;
    const picked = checks().filter((c) => c.checked).map((c) => c.value);
    dragged = picked.includes(id) ? picked : [id];

    const subject = $('.row__subject', row);
    event.dataTransfer.effectAllowed = 'move';
    event.dataTransfer.setData('text/plain', subject ? subject.textContent.trim() : '');

    // What follows the cursor is not a snapshot of the row across the list width but a short
    // chip: the message subject, or for several, how many.
    dragGhost = document.createElement('div');
    dragGhost.className = 'dragghost';
    dragGhost.textContent = dragged.length > 1
      ? (words.drag_many || '{n}').replace('{n}', dragged.length)
      : (subject ? subject.textContent.trim() : '');
    document.body.append(dragGhost);
    event.dataTransfer.setDragImage(dragGhost, 12, 12);
  });

  document.addEventListener('dragend', () => {
    dragged = null;
    markDrop(null);
    if (dragGhost) dragGhost.remove();
    dragGhost = null;
  });

  // Where it can be dropped: a marked target, but not the one that is already open:
  // a message cannot be moved to where it already is.
  const dropTarget = (node) => {
    const target = node.closest && node.closest('[data-drop]');
    return target && !target.classList.contains('is-on') ? target : null;
  };

  document.addEventListener('dragover', (event) => {
    if (!dragged) return;
    const target = dropTarget(event.target);
    markDrop(target);
    if (!target) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = 'move';
  });

  document.addEventListener('drop', (event) => {
    if (!dragged) return;
    const target = dropTarget(event.target);
    if (!target) return;
    event.preventDefault();

    const ids = dragged;
    const [what, detail = ''] = target.dataset.drop.split(':');
    dragged = null;
    markDrop(null);
    // Onto an inbox tab the sender moves, for good; onto a folder
    // and a label, the messages themselves.
    if (what === 'kind') sendLetters('/messages/kind', ids, { kind: detail });
    else sendLetters('/messages/action', ids, { action: what, detail });
  });

  // A value on click: a chip under the field writes itself into it. That is how
  // the assistant model is picked from those the service named.
  document.addEventListener('click', (event) => {
    const chip = event.target.closest('[data-fill-value]');
    const holder = chip && chip.closest('[data-fill]');
    const input = holder && $('[data-fill-input]', holder);
    if (!input) return;
    input.value = chip.dataset.fillValue;
    $$('[data-fill-value]', holder).forEach((other) => other.classList.toggle('is-on', other === chip));
    input.dispatchEvent(new Event('input', { bubbles: true }));
  });

  // ── Assistant ─────────────────────────────────────────────────────────
  //
  // Mail and search with AI. The assistant thinks for seconds, and all that time the screen
  // stays alive: the button says "writing...", and the answer takes its place when it arrives.
  // The model's answer is always text: not a single letter of it gets into the markup.

  function assistCall(path, fields) {
    return fetch(path, {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
      body: new URLSearchParams(fields),
    })
      .then((reply) => (reply.ok ? reply.json() : { ok: false, error: words.net_failed }))
      .catch(() => ({ ok: false, error: words.net_failed }));
  }

  // What the person wrote themselves: everything before the signature and the quote. The assistant
  // does not touch those: the client adds the signature, and the quote is not their text.
  function ownNodes(editor) {
    const own = [];
    let stop = null;
    for (const node of Array.from(editor.childNodes)) {
      const el = node.nodeType === 1 ? node : null;
      if (el && (el.matches('[data-signature], blockquote') || $('[data-signature]', el))) { stop = el; break; }
      own.push(node);
    }
    // After the signature, a reply has "on such a date so-and-so wrote:" and
    // the quote. If the signature is erased, the intro ends up last before
    // the quote; it is not ours either: the assistant would rewrite it as text.
    if (stop && stop.matches('blockquote')) {
      while (own.length && !own[own.length - 1].textContent.trim()) own.pop();
      if (own.length && /[:：]\s*$/.test(own[own.length - 1].textContent)) own.pop();
    }
    return own;
  }

  // The assistant's text in paragraphs. Only as text: we build the markup ourselves.
  function paragraphs(text) {
    return text.split(/\n{2,}/).map((block) => {
      const p = document.createElement('p');
      block.split('\n').forEach((line, at) => {
        if (at) p.append(document.createElement('br'));
        p.append(line);
      });
      return p;
    });
  }

  // ── Completion hint ───────────────────────────────────────────────────
  //
  // The assistant suggests how to continue a phrase; Tab accepts it, any other
  // key does not. The words stand not in the message text but on top of it, after
  // the cursor: they get into the text only when the person accepts them,
  // and neither the draft nor typing undo knows about the hint.

  let ghost = null;
  let nextTimer = 0;
  let nextTurn = 0;
  let nextCall = null;

  function dropGhost() {
    clearTimeout(nextTimer);
    // The answer to a request already sent is no longer needed, and neither is the request.
    nextTurn += 1;
    if (nextCall) { nextCall.abort(); nextCall = null; }
    if (ghost) { ghost.el.remove(); ghost = null; }
  }

  // Where the cursor is and what is written before it. null means nowhere to suggest: the text
  // is selected, the cursor is in the signature or quote, or there is something after it
  // in the line: the hint words have no room there.
  function caretPlace(editor) {
    const picked = getSelection();
    if (!picked.rangeCount || !picked.isCollapsed) return null;
    const range = picked.getRangeAt(0);
    if (!editor.contains(range.startContainer)) return null;
    const own = ownNodes(editor);
    const inOwn = range.startContainer === editor
      ? range.startOffset <= own.length
      : own.some((node) => node === range.startContainer || node.contains(range.startContainer));
    if (!inOwn) return null;

    // What stands after the cursor until the end of the line the browser itself knows: we extend
    // the selection to its edge, read it and put the cursor back.
    const node = range.startContainer;
    const offset = range.startOffset;
    let rest = '';
    if (picked.modify) {
      picked.modify('extend', 'forward', 'lineboundary');
      rest = picked.toString();
      picked.collapse(node, offset);
    }
    if (rest.trim()) return null;

    const before = [];
    if (node === editor) {
      own.slice(0, offset).forEach((part) => before.push(part.nodeType === 1 ? part.innerText : part.textContent));
    } else {
      for (const part of own) {
        if (part === node || part.contains(node)) {
          const head = document.createRange();
          head.selectNodeContents(part);
          head.setEnd(node, offset);
          before.push(head.toString());
          break;
        }
        before.push(part.nodeType === 1 ? part.innerText : part.textContent);
      }
    }
    // The editor stores a space at the end of a line as non-breaking.
    return { node, offset, before: before.join('\n').replace(/\u00a0/g, ' ') };
  }

  // Whether the cursor is still where it was remembered. Without reading the line: this is asked
  // on every cursor move, and reading the line moves the selection by itself.
  function caretStill(place) {
    const picked = getSelection();
    return picked.rangeCount > 0 && picked.isCollapsed && picked.anchorNode === place.node && picked.anchorOffset === place.offset;
  }

  function showGhost(editor, text, place) {
    const range = getSelection().getRangeAt(0);
    const rects = range.getClientRects();
    const at = rects.length ? rects[rects.length - 1] : range.getBoundingClientRect();
    const frame = editor.getBoundingClientRect();
    // On an empty line the cursor has no size; past the editor edge the words have no place.
    if (!at.height || at.top < frame.top || at.bottom > frame.bottom) return;

    // We show as many words as fit in the line up to the edge, and insert exactly
    // those later: a hint cut with an ellipsis would promise
    // one thing and insert another. The key on the right gets its own room.
    const letters = getComputedStyle(place.node.nodeType === 1 ? place.node : place.node.parentElement);
    const font = [letters.fontStyle, letters.fontWeight, letters.fontSize, letters.fontFamily].join(' ');
    const keyed = matchMedia('(hover: hover)').matches;
    const room = frame.right - at.right - parseFloat(getComputedStyle(editor).paddingRight || 0) - (keyed ? 48 : 0);
    const ruler = showGhost.ruler || (showGhost.ruler = document.createElement('canvas').getContext('2d'));
    ruler.font = font;
    const parts = text.split(' ');
    while (parts.length > 1 && ruler.measureText(parts.join(' ')).width > room) parts.pop();
    const shown = parts.join(' ');
    if (ruler.measureText(shown).width > room) return;

    const el = document.createElement('span');
    el.className = 'ghost';
    el.dataset.ghost = '';
    el.setAttribute('aria-hidden', 'true');
    el.innerHTML = '<span class="ghost__text"></span><kbd class="kbd">Tab</kbd>';
    el.firstChild.textContent = shown;
    el.style.font = font;
    el.style.left = at.right + 'px';
    el.style.top = at.top + 'px';
    el.style.height = at.height + 'px';
    (editor.closest('.editor') || editor.parentElement).append(el);
    ghost = { el, text: shown, editor, place };
  }

  function takeGhost() {
    if (!ghost) return;
    const { text, editor } = ghost;
    dropGhost();
    editor.focus();
    // Through an editor command: accepted words join the shared typing undo.
    document.execCommand('insertText', false, text);
  }

  function askNext(editor) {
    if (!editor.isConnected || document.activeElement !== editor) return;
    const place = caretPlace(editor);
    // We ask at a word boundary, after a space: in the middle of a word the hint
    // would guess whether to finish it or start a new one.
    if (!place || place.before.trim().length < 12 || !/\s$/.test(place.before)) return;
    const turn = nextTurn;
    const reply = $('[name=reply_id]', editor.closest('form') || document);
    nextCall = new AbortController();
    fetch('/assist/next', {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
      body: new URLSearchParams({ text: place.before.slice(-2000), reply_id: reply ? reply.value : '' }),
      signal: nextCall.signal,
    })
      .then((got) => (got.ok ? got.json() : null))
      .catch(() => null)
      .then((got) => {
        if (turn !== nextTurn) return;
        nextCall = null;
        if (!got || !got.more || !editor.isConnected || document.activeElement !== editor || !caretStill(place)) return;
        showGhost(editor, got.more, place);
      });
  }

  const nextEditor = (target) => (target && target.closest ? target.closest('[data-editor][data-assist-next]') : null);

  document.addEventListener('input', (event) => {
    const editor = nextEditor(event.target);
    if (!editor) return;
    dropGhost();
    // While a word is being typed with composition input, it is not a word yet.
    if (event.isComposing) return;
    nextTimer = setTimeout(() => askNext(editor), 900);
  });

  document.addEventListener('keydown', (event) => {
    if (!ghost) return;
    if (event.key === 'Tab' && !event.shiftKey && !event.ctrlKey && !event.metaKey && !event.altKey) {
      event.preventDefault();
      event.stopPropagation();
      takeGhost();
    } else if (event.key === 'Escape') {
      // Esc removes the hint, and only it: the message stays open.
      event.preventDefault();
      event.stopPropagation();
      dropGhost();
    } else if (!['Shift', 'Control', 'Alt', 'Meta'].includes(event.key)) {
      dropGhost();
    }
  }, true);

  document.addEventListener('selectionchange', () => {
    if (ghost && !(ghost.editor.isConnected && caretStill(ghost.place))) dropGhost();
  });
  // With a finger the hint is accepted by a tap; a tap elsewhere removes it.
  document.addEventListener('pointerdown', (event) => {
    if (!ghost) return;
    if (event.target.closest && event.target.closest('[data-ghost]')) { event.preventDefault(); takeGhost(); } else dropGhost();
  }, true);
  document.addEventListener('focusout', (event) => { if (ghost && event.target === ghost.editor) dropGhost(); });
  // The words stand at the cursor's place on screen: if the screen moved, they do not belong there.
  window.addEventListener('scroll', () => { if (ghost) dropGhost(); }, true);
  window.addEventListener('resize', () => { if (ghost) dropGhost(); });

  document.addEventListener('click', (event) => {
    const button = event.target.closest('[data-assist-task]');
    if (!button) return;
    const parts = composerParts();
    const panel = button.closest('[data-menu]');
    if (!parts || !panel || panel.classList.contains('is-busy')) return;

    const state = $('[data-assist-state]', panel);
    const prompt = $('[data-assist-prompt]', panel);
    const own = ownNodes(parts.editor);
    const text = own.map((node) => (node.nodeType === 1 ? node.innerText : node.textContent)).join('\n').trim();
    const task = button.dataset.assistTask;
    const field = (name) => { const input = $(`[name="${name}"]`, parts.form); return input ? input.value : ''; };

    // Nothing to write about and nothing to fix: we say so at once, without sending a request.
    if ((task === 'draft' && !prompt.value.trim() && !text && !Number(field('reply_id')))
        || (task !== 'draft' && !text)) {
      if (state) state.textContent = words.assist_nothing;
      return;
    }

    panel.classList.add('is-busy');
    if (state) state.textContent = words.assist_writing;

    assistCall('/assist/write', {
      task,
      prompt: prompt ? prompt.value : '',
      text,
      reply_id: field('reply_id'),
      subject: field('subject'),
    }).then((reply) => {
      panel.classList.remove('is-busy');
      // While we waited for the answer, the editor may have been closed or replaced by a message.
      if (!parts.editor.isConnected) return;
      if (!reply.ok) { if (state) state.textContent = reply.error || ''; return; }

      // We replace only our own text and remember what was there: one button brings it back.
      const before = own.map((node) => node.cloneNode(true));
      const subject = $('[name=subject]', parts.form);
      const subjectWas = subject ? subject.value : '';
      const fresh = paragraphs(reply.text);
      const anchor = own.length ? own[own.length - 1].nextSibling : parts.editor.firstChild;
      own.forEach((node) => node.remove());
      fresh.forEach((node) => parts.editor.insertBefore(node, anchor));
      if (subject && !subject.value.trim() && reply.subject) subject.value = reply.subject;

      const changed = () => {
        syncEditor(parts);
        parts.form.dispatchEvent(new Event('input', { bubbles: true }));
      };
      changed();
      if (state) state.textContent = '';
      if (prompt) prompt.value = '';
      panel.open = false;

      showToast({
        text: words.assist_written,
        icon: 'spark',
        act: words.assist_back,
        life: Number(root.dataset.grace) || 10,
        onAct: () => {
          if (!parts.editor.isConnected) return;
          const at = fresh.length ? fresh[fresh.length - 1].nextSibling : parts.editor.firstChild;
          fresh.forEach((node) => node.remove());
          before.forEach((node) => parts.editor.insertBefore(node, at));
          if (subject) subject.value = subjectWas;
          changed();
        },
      });
    });
  });

  // A summary of the open message.
  document.addEventListener('click', (event) => {
    const button = event.target.closest('[data-assist-brief]');
    if (!button || button.disabled) return;
    const panel = reader();
    const box = panel && $('[data-brief]', panel);
    const out = box && $('[data-brief-text]', box);
    if (!out) return;

    button.disabled = true;
    box.hidden = false;
    box.classList.add('is-busy');
    box.classList.remove('is-bad');
    out.textContent = button.dataset.busy || '';

    assistCall('/assist/brief', { id: button.dataset.assistBrief }).then((reply) => {
      if (!box.isConnected) return;
      box.classList.remove('is-busy');
      box.classList.toggle('is-bad', !reply.ok);
      out.textContent = reply.ok ? reply.text : (reply.error || '');
      // It worked: the button has done its job; if not, it can be pressed again.
      if (reply.ok) button.parentElement.remove(); else button.disabled = false;
    });
  });

  // The assistant's other jobs on a message: a thread summary, translation,
  // reply options. They work the same: a button, a block under the message header,
  // text in it; for reply options, buttons instead of text.
  const ASSIST_PATHS = { thread: '/assist/thread', translate: '/assist/translate', replies: '/assist/replies' };

  document.addEventListener('click', (event) => {
    const close = event.target.closest('[data-assist-close]');
    if (close) { close.closest('[data-assist-out]').hidden = true; return; }

    const button = event.target.closest('[data-assist-box]');
    if (!button || button.disabled) return;
    const kind = button.dataset.assistBox;
    const panel = reader();
    const box = panel && $(`[data-assist-out="${kind}"]`, panel);
    const out = box && $('[data-assist-text]', box);
    if (!out) return;
    const picks = $('[data-assist-picks]', box);

    button.disabled = true;
    box.hidden = false;
    box.classList.add('is-busy');
    box.classList.remove('is-bad');
    out.hidden = false;
    out.textContent = button.dataset.busy || '';
    if (picks) picks.replaceChildren();
    box.scrollIntoView({ block: 'nearest' });

    assistCall(ASSIST_PATHS[kind], { id: button.dataset.assistId }).then((reply) => {
      button.disabled = false;
      if (!box.isConnected) return;
      box.classList.remove('is-busy');
      box.classList.toggle('is-bad', !reply.ok);
      if (!reply.ok) { out.textContent = reply.error || ''; return; }

      if (kind !== 'replies') { out.textContent = reply.text; return; }
      // Options as buttons: the chosen one goes into the reply under the message.
      out.hidden = true;
      picks.replaceChildren(...(reply.replies || []).map((text) => {
        const pick = document.createElement('button');
        pick.type = 'button';
        pick.className = 'brief__pick';
        pick.dataset.replyPick = '';
        pick.textContent = text;
        return pick;
      }));
    });
  });

  // The chosen reply option: we open the reply under the message and put the text
  // in place of the empty first line, above the signature and the quote.
  document.addEventListener('click', (event) => {
    const pick = event.target.closest('[data-reply-pick]');
    if (!pick) return;
    const text = pick.textContent;
    const href = pick.closest('[data-assist-picks]').dataset.replyHref;
    Promise.resolve(showPanel(href)).then(() => {
      const parts = composerParts();
      if (!parts || !parts.editor) return;
      const own = ownNodes(parts.editor);
      // Something is already typed in the reply: we do not overwrite it with someone else's text.
      if (own.some((node) => node.textContent.trim())) return;
      const fresh = paragraphs(text);
      const anchor = own.length ? own[own.length - 1].nextSibling : parts.editor.firstChild;
      own.forEach((node) => node.remove());
      fresh.forEach((node) => parts.editor.insertBefore(node, anchor));
      syncEditor(parts);
      parts.form.dispatchEvent(new Event('input', { bubbles: true }));
      parts.editor.focus();
      caretToOwn(parts.editor);
    });
  });

  // ── Proofreading ──────────────────────────────────────────────────────
  //
  // The assistant names mistakes one by one: what is there, what to replace it with and why.
  // Whether to fix them is the person's decision: the assistant also has "fix everything silently",
  // but a silent fix hides what exactly changed.

  // Finds a fragment in what the person wrote themselves and replaces it.
  // We search by text pieces: a fragment split by formatting (half
  // a word in bold) is left alone for the person to fix.
  function replaceOwn(editor, from, to) {
    for (const root of ownNodes(editor)) {
      const nodes = root.nodeType === 3 ? [root] : [];
      if (root.nodeType === 1) {
        const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
        while (walker.nextNode()) nodes.push(walker.currentNode);
      }
      for (const node of nodes) {
        const at = node.nodeValue.indexOf(from);
        if (at === -1) continue;
        node.nodeValue = node.nodeValue.slice(0, at) + to + node.nodeValue.slice(at + from.length);
        return true;
      }
    }
    return false;
  }

  function proofLeft(box) {
    const left = $$('[data-proof-item]', box).length;
    $('[data-proof-all]', box).hidden = left < 2;
    if (!left) {
      $('[data-proof-state]', box).textContent = words.assist_proof_done || '';
      $('[data-proof-state]', box).hidden = false;
    }
  }

  function takeFix(box, item) {
    const parts = composerParts();
    if (!parts) return;
    const done = replaceOwn(parts.editor, item.dataset.from, item.dataset.to);
    // The text was rewritten already, so there is nothing to fix: the row goes away silently.
    item.remove();
    if (done) {
      syncEditor(parts);
      parts.form.dispatchEvent(new Event('input', { bubbles: true }));
    }
    proofLeft(box);
  }

  document.addEventListener('click', (event) => {
    const box = $('[data-proof]');
    if (!box) return;

    if (event.target.closest('[data-proof-close]')) { box.hidden = true; return; }
    if (event.target.closest('[data-proof-all]')) { $$('[data-proof-item]', box).forEach((item) => takeFix(box, item)); return; }
    const take = event.target.closest('[data-proof-take]');
    if (take) { takeFix(box, take.closest('[data-proof-item]')); return; }
    const skip = event.target.closest('[data-proof-skip]');
    if (skip) { skip.closest('[data-proof-item]').remove(); proofLeft(box); return; }

    const button = event.target.closest('[data-assist-proof]');
    if (!button) return;
    const parts = composerParts();
    if (!parts || box.classList.contains('is-busy')) return;
    const state = $('[data-proof-state]', box);
    const list = $('[data-proof-list]', box);
    const text = ownNodes(parts.editor).map((node) => (node.nodeType === 1 ? node.innerText : node.textContent)).join('\n').trim();

    closePops();
    box.hidden = false;
    list.replaceChildren();
    state.hidden = false;
    $('[data-proof-all]', box).hidden = true;
    box.classList.remove('is-bad');
    if (!text) { state.textContent = words.assist_nothing; return; }
    state.textContent = words.assist_proofing;
    box.classList.add('is-busy');
    box.scrollIntoView({ block: 'nearest' });

    assistCall('/assist/proof', { text }).then((reply) => {
      if (!box.isConnected) return;
      box.classList.remove('is-busy');
      if (!reply.ok) { box.classList.add('is-bad'); state.textContent = reply.error || ''; return; }
      const fixes = reply.fixes || [];
      if (!fixes.length) { state.textContent = words.assist_proof_clean; return; }
      state.hidden = true;
      list.replaceChildren(...fixes.map((fix) => {
        const item = document.createElement('li');
        item.className = 'proof__item';
        item.dataset.proofItem = '';
        item.dataset.from = fix.from;
        item.dataset.to = fix.to;
        item.innerHTML = '<span class="proof__change"><del class="proof__from"></del>'
          + iconMarkup('arrow-right', 'icon--sm') + '<ins class="proof__to"></ins></span>'
          + '<span class="proof__why"></span>'
          + '<span class="proof__acts"><button class="btn btn--sm btn--outline" type="button" data-proof-take></button>'
          + '<button class="btn btn--sm" type="button" data-proof-skip></button></span>';
        $('.proof__from', item).textContent = fix.from;
        $('.proof__to', item).textContent = fix.to;
        $('.proof__why', item).textContent = fix.why || '';
        $('[data-proof-take]', item).textContent = words.assist_proof_take;
        $('[data-proof-skip]', item).textContent = words.assist_proof_skip;
        return item;
      }));
      proofLeft(box);
      // The list grew: we bring it into view once more, at full height.
      box.scrollIntoView({ block: 'nearest' });
    });
  });

  // ── What needs action ─────────────────────────────────────────────────
  //
  // On Today the assistant reads people's fresh messages and names what is
  // expected in each. It is computed once a day; the arrow recomputes.

  document.addEventListener('click', (event) => {
    const box = $('[data-todo]');
    if (!box) return;
    if (event.target.closest('[data-todo-close]')) { box.hidden = true; return; }

    const button = event.target.closest('[data-assist-today]');
    if (!button || box.classList.contains('is-busy')) return;
    const out = $('[data-todo-text]', box);
    const list = $('[data-todo-list]', box);

    box.hidden = false;
    box.classList.add('is-busy');
    box.classList.remove('is-bad');
    out.hidden = false;
    out.textContent = button.dataset.busy || '';
    list.replaceChildren();

    assistCall('/assist/today', { again: button.dataset.assistToday === 'again' ? '1' : '' }).then((reply) => {
      if (!box.isConnected) return;
      box.classList.remove('is-busy');
      box.classList.toggle('is-bad', !reply.ok);
      if (!reply.ok) { out.textContent = reply.error || ''; return; }
      const items = reply.items || [];
      if (!items.length) { out.textContent = reply.nothing || ''; return; }
      out.hidden = true;
      list.replaceChildren(...items.map((todo) => {
        const item = document.createElement('li');
        const link = document.createElement('a');
        link.className = 'todo__item';
        link.href = '/mail?id=' + encodeURIComponent(todo.id);
        [['todo__what', todo.what], ['todo__due', todo.due], ['todo__from', `${todo.sender} · ${todo.subject}`], ['todo__when', todo.when]]
          .forEach(([cls, value]) => {
            if (!value) return;
            const span = document.createElement('span');
            span.className = cls;
            span.textContent = value;
            link.append(span);
          });
        item.append(link);
        return item;
      }));
    });
  });

  // A question about the mail: what is typed in the search goes to the assistant, and the answer
  // stands above the list, with links to the messages it is based on.
  document.addEventListener('click', (event) => {
    if (event.target.closest('[data-answer-close]')) {
      const box = $('[data-answer]');
      if (box) box.hidden = true;
      return;
    }

    const button = event.target.closest('[data-assist-ask]');
    if (!button) return;
    const input = $('[data-search-input]');
    const box = $('[data-answer]');
    if (!input || !box) return;
    const question = input.value.trim();
    if (!question) { input.focus(); return; }
    if (box.classList.contains('is-busy')) return;

    const out = $('[data-answer-text]', box);
    const list = $('[data-answer-list]', box);
    $('[data-answer-title]', box).textContent = question;
    out.textContent = words.assist_searching;
    list.textContent = '';
    box.hidden = false;
    box.classList.add('is-busy');
    box.classList.remove('is-bad');

    assistCall('/assist/ask', { q: question }).then((reply) => {
      if (!box.isConnected) return;
      box.classList.remove('is-busy');
      box.classList.toggle('is-bad', !reply.ok);
      out.textContent = reply.ok ? reply.text : (reply.error || '');
      (reply.letters || []).forEach((letter) => {
        const item = document.createElement('li');
        const link = document.createElement('a');
        link.className = 'brief__item';
        link.href = '/mail?id=' + encodeURIComponent(letter.id);
        // The source message opens in the panel like any other.
        link.dataset.rowLink = '';
        [['brief__n', `[${letter.n}]`], ['brief__what', letter.subject], ['brief__who', `${letter.sender} · ${letter.when}`]]
          .forEach(([cls, value]) => {
            const span = document.createElement('span');
            span.className = cls;
            span.textContent = value;
            link.append(span);
          });
        item.append(link);
        list.append(item);
      });
    });
  });

  // It comes last among the submit handlers: the "really?" question, assembling
  // the message in the editor and the rest have had their say by then.
  if (app) document.addEventListener('submit', (event) => {
    const form = event.target;
    if (event.defaultPrevented || !form.matches || !form.matches('form[data-live]')) return;
    event.preventDefault();
    closePops();
    sendForm(form, event.submitter);
  });

  // ── Keys ──────────────────────────────────────────────────────────────

  const typing = (el) => !!el && (/^(INPUT|TEXTAREA|SELECT)$/.test(el.tagName) || el.isContentEditable);

  document.addEventListener('keydown', (event) => {
    // Escape works everywhere and unwinds layers from the top down: first
    // what lies on top of everything closes.
    if (event.key === 'Escape') {
      if (closeCtx()) return;                                  // the right-click menu
      if (dialog && dialog.open) return;                       // the dialog closes itself
      if ($('[data-keys][open]')) return;                      // and so does the keyboard help
      if (closePeek()) return;
      if ($$(popSelector).some((p) => p.open)) { closePops(); return; }
      const panel = $('[data-search-panel]');
      if (panel && !panel.hidden) { panel.hidden = true; return; }
      if (app && app.classList.contains('is-nav')) { app.classList.remove('is-nav'); return; }
      if (typing(document.activeElement)) { document.activeElement.blur(); return; }
      // A reply under a message closes before the message itself.
      if (onMail() && closeReply()) return;
      const close = $('[data-close]');
      if (close && onMail()) closeReader(close.getAttribute('href'));
      return;
    }

    // Ctrl+Enter in the editor sends. The only key that
    // works while typing: hands on the keyboard, the message is finished.
    if ((event.ctrlKey || event.metaKey) && event.key === 'Enter') {
      const form = event.target.closest && event.target.closest('[data-composer]');
      const send = form && $('.letter__foot > .btn--primary[type=submit]', form);
      if (send) { event.preventDefault(); form.requestSubmit(send); }
      return;
    }

    if (typing(document.activeElement) || event.metaKey || event.ctrlKey || event.altKey) return;
    if (dialog && dialog.open) return;

    const key = event.key;

    // All keys by the question mark. In the Russian layout it sits on
    // the seven, but arrives as the same character.
    if (key === '?') {
      const keys = $('[data-keys]');
      if (keys && keys.showModal && !keys.open) { event.preventDefault(); keys.showModal(); }
      return;
    }

    // Search and "compose" on any screen: the "Compose" button with its key
    // stands in the side panel everywhere, and the key must work
    // everywhere too, not only in mail.
    if (key === '/') {
      const input = $('[data-search-input]');
      if (input) { event.preventDefault(); input.focus(); input.select(); }
      return;
    }

    // In the Russian layout too.
    if (key === 'c' || key === 'с') {
      event.preventDefault();
      if (onMail()) openHref('/mail?compose=new');
      else visit('/mail?compose=new');
      return;
    }

    // Undo the last action, while the toast with "undo" is on screen.
    // The fresh toast is last in the stack, so it is the "last" one.
    if (key === 'z' || key === 'я') {
      const undo = $$('.toast__act[type=submit]', toastStack || undefined).pop();
      if (undo) { event.preventDefault(); undo.click(); }
      return;
    }

    if (!onMail()) return;

    const links = $$('.row [data-row-link]');
    let current = links.indexOf(document.activeElement);

    // Reply, reply all, forward: when a message is open.
    const open = reader();
    if (open && open.dataset.kind === 'letter') {
      const mode = { r: 'reply', к: 'reply', a: 'reply-all', ф: 'reply-all', f: 'forward', а: 'forward' }[key];
      if (mode) {
        event.preventDefault();
        showPanel(`/mail?compose=${mode}&id=${open.dataset.message}`);
        return;
      }
    }

    if ((key === 'x' || key === 'ч') && current !== -1) {
      event.preventDefault();
      const box = $('[data-row-check]', links[current].closest('.row'));
      if (box) { box.checked = !box.checked; refreshPicked(); }
      return;
    }

    // Actions use the familiar letters of mail programs. On the checked ones, and
    // if nothing is checked, on the open message or the focused
    // row. Each is also a button: there are no hidden commands.
    const action = { e: 'archive', у: 'archive', '#': 'trash', '!': 'spam', s: 'flag', ы: 'flag' }[key];
    if (action) {
      const bulk = $('[data-bulk]');
      if (bulk && checks().some((c) => c.checked)) {
        event.preventDefault();
        submitAction(bulk, action);
      } else if (open && open.dataset.kind === 'letter') {
        event.preventDefault();
        submitAction($('#letter-tools'), action);
      } else if (bulk && current !== -1) {
        event.preventDefault();
        const box = $('[data-row-check]', links[current].closest('.row'));
        if (box) { box.checked = true; submitAction(bulk, action); }
      }
      return;
    }

    const step = (key === 'j' || key === 'о' || key === 'ArrowDown') ? 1
               : (key === 'k' || key === 'л' || key === 'ArrowUp') ? -1 : 0;
    if (!step || !links.length) return;
    event.preventDefault();

    // From the open row, if focus has not been placed anywhere yet.
    if (current === -1) current = links.findIndex((link) => link.closest('.row').classList.contains('is-open'));
    const next = links[current + step] || links[step > 0 ? 0 : links.length - 1];
    if (next) next.focus();
  });

  // The first screen came as a page: it gets the same as every next one;
  // the message panel in it could have arrived already open.
  if (app) afterScreen();
  // A message frame also exists outside screens, on the print sheet; look
  // switchers, on the styleguide.
  else { fitFrames(); bindLooks(); bindNotify(); bindKeys(); }

  // Styleguide: the "ask for a line" button.
  const guidePrompt = $('[data-guide-prompt]');
  if (guidePrompt) guidePrompt.addEventListener('click', () => {
    ask({ title: words.search_save_ask || 'Name?', input: 'Invoices with attachments' });
  });

  // Styleguide: a live toast, while the samples on the page go
  // nowhere: there is nothing to undo on the styleguide.
  const guideToast = $('[data-guide-toast]');
  if (guideToast) guideToast.addEventListener('click', () => {
    showToast({ text: words.toast_demo, act: words.undo_action, life: Number(root.dataset.grace) || 10 });
  });
  document.addEventListener('submit', (event) => {
    if (event.target.matches('[data-guide-still]')) event.preventDefault();
  });
})();

// ── Settings: contents and anchors ──────────────────────────────────────
//
// The settings screen also arrives without a page reload, so the binding
// repeats on every arrival of the screen rather than once at load.
(() => {
  'use strict';
  // How to open an anchor on the screen that is in view now.
  let reveal = () => {};

  function bind() {
    const page = document.querySelector('[data-spy]');
    reveal = () => {};
    if (!page) return;

    const links = Array.from(page.querySelectorAll('.toc__item'));
    const sections = links
      .map((link) => document.getElementById(link.getAttribute('href').slice(1)))
      .filter(Boolean);

    // Arrived by an anchor at a mailbox or a section inside a disclosure: we open
    // it and all its parents; otherwise after saving the person would see
    // a closed row and look for where their form went.
    reveal = () => {
      const id = decodeURIComponent(location.hash.slice(1));
      const target = id && document.getElementById(id);
      if (!target) return;
      for (let node = target; node && node !== page; node = node.parentElement) {
        if (node.tagName === 'DETAILS') node.open = true;
      }
      target.scrollIntoView({ block: 'start' });
    };

    const toc = page.querySelector('.toc');
    let shown = null;

    // Where we are now: the last section whose top has passed under the top of the page.
    //
    // "Top" is where a section lands by an anchor: on a narrow screen this is not the edge
    // of the page but the bottom of the sticky contents strip. While the threshold was one for
    // all widths, the neighbouring section was highlighted on a phone after navigating.
    function spy() {
      if (!sections.length) return;
      const landing = parseFloat(getComputedStyle(sections[0]).scrollMarginTop) || 0;
      const top = page.getBoundingClientRect().top + landing + 16;
      let current = sections[0];
      sections.forEach((section) => { if (section.getBoundingClientRect().top <= top) current = section; });
      links.forEach((link) => link.classList.toggle('is-on', link.getAttribute('href') === '#' + current.id));

      // The contents strip is longer than the screen: the highlighted item slides to its
      // middle, otherwise it glows somewhere past the edge.
      if (current === shown) return;
      shown = current;
      const link = links.find((item) => item.getAttribute('href') === '#' + current.id);
      if (link && toc && toc.scrollWidth > toc.clientWidth) {
        toc.scrollTo({ left: link.offsetLeft - (toc.clientWidth - link.offsetWidth) / 2, behavior: 'smooth' });
      }
    }

    page.addEventListener('scroll', spy, { passive: true });
    reveal();
    spy();
    // From this frame the page scrolls smoothly, but only on a click in the
    // contents; the arrival itself landed on the anchor at once.
    requestAnimationFrame(() => requestAnimationFrame(() => page.classList.add('is-settled')));
  }

  window.addEventListener('hashchange', () => reveal());
  document.addEventListener('mailrust:screen', bind);
  // The first screen is already in place: its event fired before we started listening.
  bind();
})();

// ── Print ───────────────────────────────────────────────────────────────
// The print page was opened exactly for this: the dialog starts by itself, and once
// it is closed, the tab closes after it so they do not pile up.
(() => {
  'use strict';
  if (!document.body.hasAttribute('data-print')) return;
  window.addEventListener('load', () => {
    window.print();
    window.addEventListener('afterprint', () => window.close());
  });
})();

// ── Sign-in and placeholder backgrounds ─────────────────────────────────
//
// There are many lines, and styles cannot build this, while one canvas holds them all
// in one frame. Whoever turned off animations in the system sees a still
// picture.
(() => {
  'use strict';
  const flow = document.querySelector('[data-flow]');
  const letters = document.querySelector('[data-letters]');
  if (!flow && !letters) return;

  const still = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  const dpr = Math.min(window.devicePixelRatio || 1, 1.5);

  // Colors are taken from the theme, not written here: the background must not drift from
  // the rest of the interface. We ask via a probe element: the
  // variable itself holds a "light or dark" formula, while the canvas needs
  // a ready color.
  const probe = document.createElement('i');
  probe.hidden = true;
  document.body.append(probe);
  const tone = (name) => {
    probe.style.color = `var(${name})`;
    return getComputedStyle(probe).color;
  };

  // The canvas fits its place: without that lines blur on dense
  // screens and stretch when the window width changes.
  function fit(canvas, ctx) {
    const w = canvas.clientWidth, h = canvas.clientHeight;
    canvas.width = Math.floor(w * dpr);
    canvas.height = Math.floor(h * dpr);
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    return [w, h];
  }

  const system = window.matchMedia('(prefers-color-scheme: dark)');

  // Streams. Each line is the sum of three sinusoids with different periods: one
  // looks like a school graph, three give a lively non-repeating course.
  if (flow) {
    const ctx = flow.getContext('2d');
    const palette = () => [tone('--ink'), tone('--ink-muted'), tone('--ink-faint'), tone('--line-strong')];
    let colors = palette();
    let [w, h] = fit(flow, ctx);

    const lines = Array.from({ length: 30 }, (_, i) => ({
      offset: i / 30,
      amp: 26 + Math.sin(i * 1.7) * 34,
      freq: 0.9 + (i % 5) * 0.22,
      speed: 0.00016 + (i % 7) * 0.000035,
      phase: i * 0.42,
      width: i % 4 === 0 ? 1.6 : 1,
    }));

    const draw = (time) => {
      ctx.clearRect(0, 0, w, h);
      // Diagonally: horizontal ones would read as interference on the screen.
      ctx.save();
      ctx.translate(w / 2, h / 2);
      ctx.rotate(-0.22);
      ctx.translate(-w / 2, -h / 2);

      lines.forEach((line, i) => {
        // The range is wider than the canvas: rotation eats the corners.
        const baseY = h * (-0.35 + line.offset * 1.75);
        const t = time * line.speed + line.phase;

        ctx.beginPath();
        for (let x = -w * 0.55; x <= w * 1.55; x += 26) {
          const k = x / w;
          const y = baseY
            + Math.sin(k * 6.0 * line.freq + t) * line.amp
            + Math.sin(k * 2.3 * line.freq - t * 1.7) * line.amp * 0.55
            + Math.sin(k * 11.0 * line.freq + t * 0.6) * line.amp * 0.18;
          if (x <= -w * 0.55) ctx.moveTo(x, y); else ctx.lineTo(x, y);
        }
        ctx.strokeStyle = colors[i % colors.length];
        ctx.globalAlpha = 0.3 + (i % 4) * 0.14;
        ctx.lineWidth = line.width;
        ctx.stroke();
      });
      ctx.restore();
    };

    const start = performance.now();
    let last = 0;
    const frame = (now) => {
      if (!still) requestAnimationFrame(frame);
      // Thirty frames are enough for a background: the motion is slow.
      if (document.hidden || now - last < 33) return;
      last = now;
      draw(now - start);
    };

    window.addEventListener('resize', () => { [w, h] = fit(flow, ctx); if (still) draw(0); });
    system.addEventListener('change', () => { colors = palette(); if (still) draw(0); });
    if (still) draw(0); else requestAnimationFrame(frame);
  }

  // Messages fly to the mailbox, land in it and fade out.
  if (letters) {
    const ctx = letters.getContext('2d');
    let ink = tone('--ink'), accent = tone('--accent-line');
    let [w, h] = fit(letters, ctx);
    let flock = [];

    // A message is a short segment heading to the centre. Not a dot: a dot
    // reads as dust, a segment as motion.
    const letter = (seeded) => {
      const far = Math.max(w, h) * (0.62 + Math.random() * 0.5);
      return {
        angle: Math.random() * Math.PI * 2,
        // On the first draw we scatter them along the whole path, otherwise the page
        // opens empty and fills up before your eyes.
        dist: seeded ? Math.random() * far : far,
        start: far,
        speed: 0.12 + Math.random() * 0.22,
        len: 26 + Math.random() * 70,
        bright: Math.random() < 0.14,
      };
    };

    const fill = () => {
      flock = Array.from({ length: Math.round(Math.min(140, Math.max(46, w / 11))) }, () => letter(true));
    };

    const draw = () => {
      ctx.clearRect(0, 0, w, h);
      const cx = w / 2, cy = h / 2;
      const rx = Math.max(220, Math.min(w * 0.42, 420)), ry = Math.max(150, Math.min(h * 0.3, 210));

      flock.forEach((l, i) => {
        const x = cx + Math.cos(l.angle) * l.dist;
        const y = cy + Math.sin(l.angle) * l.dist;
        const tx = cx + Math.cos(l.angle) * (l.dist + l.len);
        const ty = cy + Math.sin(l.angle) * (l.dist + l.len);
        // The closer to the mailbox, the brighter: a message "arrives" rather than fading.
        const closeness = 1 - Math.min(1, l.dist / l.start);
        // But near the words it fades: a line across the title is interference, not
        // a picture. The words occupy an oval in the middle.
        const near = Math.hypot((x - cx) / rx, (y - cy) / ry);
        const fade = Math.max(0, Math.min(1, (near - 1) / 0.5));

        ctx.globalAlpha = (0.06 + closeness * 0.5) * fade;
        ctx.strokeStyle = l.bright ? accent : ink;
        ctx.lineWidth = l.bright ? 1.6 : 1;
        ctx.beginPath();
        ctx.moveTo(x, y);
        ctx.lineTo(tx, ty);
        ctx.stroke();

        if (!still) {
          l.dist -= l.speed * (1 + closeness * 2.4);
          // Reached the mailbox: it goes past the edge and flies again.
          if (near <= 1) flock[i] = letter(false);
        }
      });

      // The browser does not give frames to a hidden tab by itself, so there is no need
      // to watch for that here.
      if (!still) requestAnimationFrame(draw);
    };

    window.addEventListener('resize', () => { [w, h] = fit(letters, ctx); fill(); if (still) draw(); });
    system.addEventListener('change', () => { ink = tone('--ink'); accent = tone('--accent-line'); if (still) draw(); });
    fill();
    draw();
  }
})();
