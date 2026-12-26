// Execution Context: MAIN world (page JavaScript context).
// Responsibilities: intercept window.fetch & XMLHttpRequest SSE streams, parse Yuanbao frames,
// and expose MAIN-world DOM helpers (__wbEnsureFileInputMounted) that require native prototype access.
(function () {
  const RATE_LIMIT_RE = /过于频繁|频率过快|稍后再发|稍后再试|请稍后重试|too frequently|rate limit|too many requests|too fast|usage cap|usage limit/i;
  function isRateLimitText(msg) {
    return Boolean(msg && RATE_LIMIT_RE.test(String(msg)));
  }
  if (typeof window !== 'undefined' && window.__wbYuanbaoHookInstalled) return;
  if (typeof window !== 'undefined') window.__wbYuanbaoHookInstalled = true;

  const EXCLUDED_CHAT_SEGMENTS = /^(?:prechat|title|repeat|stop|clear|feedback|share)$/i;
  const CONTROL_LINE_RE = /^\[(?:MSGINDEX|TRACEID):[^\]]*\]$/i;

  function isYuanbaoChatUrl(url) {
    if (!url) return false;
    const raw = String(url);
    const m = /\/api\/chat\/([^/?#]+)/i.exec(raw);
    if (!m) return false;
    const seg = m[1];
    if (!seg || EXCLUDED_CHAT_SEGMENTS.test(seg)) return false;
    // Also exclude sub-actions like /api/chat/<id>/title or /api/chat/<id>/stop
    const restMatch = /\/api\/chat\/[^/?#]+\/([^/?#]+)/i.exec(raw);
    if (restMatch && EXCLUDED_CHAT_SEGMENTS.test(restMatch[1])) return false;
    return true;
  }

  function extractItemText(item) {
    if (!item || typeof item !== 'object') return '';
    if (typeof item.msg === 'string') return item.msg;
    if (typeof item.content === 'string') return item.content;
    if (typeof item.text === 'string') return item.text;
    return '';
  }

  function createYuanbaoStreamParser(emit, options) {
    const debugUnknown = Boolean(
      (options && options.debugUnknown) ||
        (typeof window !== 'undefined' && window.__WB_DEBUG_SSE__)
    );
    let lineBuf = '';
    let doneEmitted = false;
    let errored = false;

    function emitDoneOnce() {
      if (doneEmitted) return;
      doneEmitted = true;
      emit('done', '');
    }

    function emitErrorOnce(msg) {
      if (errored || doneEmitted) return;
      errored = true;
      emit('error', '', msg || 'Yuanbao stream error');
    }

    function processLine(line) {
      const trimmed = line.replace(/\r$/, '');
      if (!trimmed.startsWith('data:')) return;
      const raw = trimmed.slice(5).trim();
      if (!raw) return;
      if (raw === '[DONE]') {
        emitDoneOnce();
        return;
      }
      if (CONTROL_LINE_RE.test(raw)) return;

      let obj;
      try {
        obj = JSON.parse(raw);
      } catch (_) {
        return;
      }
      if (!obj || typeof obj !== 'object') return;

      const t = obj.type;
      if (t === 'tips') return;

      if (t === 'deepSearch') {
        if (Array.isArray(obj.contents)) {
          for (const item of obj.contents) {
            if (item && item.type === 'text') {
              const txt = extractItemText(item);
              if (txt && !CONTROL_LINE_RE.test(txt.trim())) {
                emit('thinking', txt);
              }
            }
          }
        }
        return;
      }

      if (t === 'deepSearchAgent') {
        if (Array.isArray(obj.contents)) {
          for (const item of obj.contents) {
            if (item && item.type === 'text') {
              const txt = extractItemText(item);
              if (txt && !CONTROL_LINE_RE.test(txt.trim())) {
                emit('text', txt);
              }
            }
          }
        }
        return;
      }

      if (t === 'text' || t === 'answer' || t === 'content') {
        const text = extractItemText(obj);
        if (text && !CONTROL_LINE_RE.test(text.trim())) {
          emit('text', text);
        }
        return;
      }

      if (t === 'meta') {
        if (typeof obj.modelErrorCode === 'number' && obj.modelErrorCode !== 0) {
          emitErrorOnce(
            obj.modelErrorMsg || obj.msg || 'Yuanbao modelErrorCode=' + obj.modelErrorCode
          );
          return;
        }
        if (obj.stopReason) {
          emitDoneOnce();
        }
        return;
      }

      if (debugUnknown) {
        emit('debug_sse', JSON.stringify({ provider: 'yuanbao', type: t || null, sample: raw.slice(0, 400) }));
      }
    }

    return {
      pushChunk(chunk) {
        if (!chunk) return;
        lineBuf += chunk;
        const lines = lineBuf.split('\n');
        lineBuf = lines.pop() || '';
        for (const line of lines) {
          processLine(line);
        }
      },
      finish() {
        if (lineBuf.trim()) {
          processLine(lineBuf);
          lineBuf = '';
        }
        if (!errored) emitDoneOnce();
      },
      isDoneEmitted() {
        return doneEmitted;
      },
      isErrored() {
        return errored;
      },
    };
  }

  function hasUsableFileInput() {
    const inputs = document.querySelectorAll('input[type="file"]');
    for (const inp of inputs) {
      if ((inp.getAttribute('accept') || '').trim().length > 0 && (!inp.files || inp.files.length === 0)) {
        return true;
      }
    }
    return false;
  }

  // MAIN-world silent file input mounting helper:
  // Yuanbao mounts <input type="file" accept="..."> lazily after clicking "添加" -> "本地文件".
  async function ensureFileInputMounted() {
    if (hasUsableFileInput()) {
      return true;
    }

    const isVisible = (el) => !!(el && el.offsetWidth > 0 && el.offsetHeight > 0);
    const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
    const getNodeLabel = (el) =>
      (
        el.getAttribute('aria-label') ||
        el.getAttribute('title') ||
        el.textContent ||
        ''
      )
        .trim()
        .toLowerCase();

    // 3-tier matching so outer container DIVs are never clicked by mistake:
    // 1) exact match (===) on interactive elements
    // 2) includes match on interactive elements
    // 3) exact match (===) on leaf div/span only
    const findClickableByLabels = (labels, extraSelectors) => {
      if (Array.isArray(extraSelectors)) {
        for (const sel of extraSelectors) {
          const found = document.querySelector(sel);
          if (isVisible(found)) return found;
        }
      }
      const interactiveSel = 'button, [role="menuitem"], [role="button"], span[role="button"], li, a';
      const interactiveNodes = document.querySelectorAll(interactiveSel);
      for (const el of interactiveNodes) {
        if (!isVisible(el)) continue;
        const text = getNodeLabel(el);
        if (!text || text.length > 24) continue;
        for (const label of labels) {
          if (text === label) return el;
        }
      }
      for (const el of interactiveNodes) {
        if (!isVisible(el)) continue;
        const text = getNodeLabel(el);
        if (!text || text.length > 24) continue;
        for (const label of labels) {
          if (text.includes(label)) return el;
        }
      }
      const leafNodes = document.querySelectorAll('div, span');
      for (const el of leafNodes) {
        if (!isVisible(el) || el.children.length > 0) continue;
        const text = getNodeLabel(el);
        if (!text || text.length > 24) continue;
        for (const label of labels) {
          if (text === label) return el;
        }
      }
      return null;
    };

    // Prefer browser-level CDP Page.setInterceptFileChooserDialog when scheduled by gateway;
    // only suppress HTMLInputElement.prototype.click as a local fallback if invoked standalone.
    const cdpIntercepted = Boolean(window.__WB_CDP_FILE_CHOOSER_INTERCEPTED__);
    const origInputClick = cdpIntercepted ? null : HTMLInputElement.prototype.click;
    if (!cdpIntercepted && origInputClick) {
      HTMLInputElement.prototype.click = function () {
        if (this && String(this.type || '').toLowerCase() === 'file') {
          return;
        }
        return origInputClick.apply(this, arguments);
      };
    }

    try {
      const addBtn = findClickableByLabels(
        ['添加', '上传文件', '上传附件', '附件'],
        [
          '[class*="UploadButton"]',
          '[class*="AddButton"]',
          '[class*="FileUpload"]',
          '[data-testid*="upload"]',
        ]
      );
      if (addBtn) {
        addBtn.click();
        await sleep(60);
      }

      if (!hasUsableFileInput()) {
        const localFileItem = findClickableByLabels(['本地文件', '从本地上传', '上传文件']);
        if (localFileItem) {
          localFileItem.click();
        }
      }

      for (let i = 0; i < 16; i++) {
        if (hasUsableFileInput()) {
          return true;
        }
        await sleep(50);
      }
      return hasUsableFileInput();
    } finally {
      if (origInputClick) {
        HTMLInputElement.prototype.click = origInputClick;
      }
    }
  }

  if (typeof window !== 'undefined') {
    window.__wbCreateYuanbaoParser = createYuanbaoStreamParser;
    window.__wbIsYuanbaoChatUrl = isYuanbaoChatUrl;
    window.__wbEnsureFileInputMounted = ensureFileInputMounted;
  }
  if (typeof module !== 'undefined' && module.exports) {
    module.exports = { createYuanbaoStreamParser, isYuanbaoChatUrl };
  }
  if (typeof window === 'undefined') return;

  function isTargetRequest(method, url) {
    return String(method || 'GET').toUpperCase() === 'POST' && isYuanbaoChatUrl(url);
  }

  function makeEmitter() {
    const turnId = window.__WB_ACTIVE_TURN_ID__ || '';
    const eventName = window.__WB_CHANNEL_EVENT__;
    let seq = 1;
    return function emit(kind, text, error) {
      if (!eventName || !turnId) return;
      window.dispatchEvent(
        new CustomEvent(eventName, {
          detail: {
            turn_id: turnId,
            seq: seq++,
            kind,
            text: text || '',
            error: error || '',
          },
        })
      );
    };
  }

  // 1) Intercept window.fetch
  const origFetch = window.fetch;
  if (typeof origFetch === 'function') {
    window.fetch = async function (input, init) {
      const url = typeof input === 'string' ? input : (input && input.url) || '';
      const method = (init && init.method) || (input && input.method) || 'GET';
      const res = await origFetch.apply(this, arguments);

      if (isTargetRequest(method, url)) {
        const emit = makeEmitter();
        if (res.status === 429) {
          emit('rate_limited', '', 'HTTP 429 from Yuanbao chat');
          return res;
        }
        if (!res.ok || !res.body) {
            try {
              const errBody = await res.clone().text();
              if (isRateLimitText(errBody)) {
                emit('rate_limited', '', 'HTTP ' + res.status + ': ' + errBody.slice(0, 200));
                return res;
              }
            } catch (_) {}
            emit('error', '', 'HTTP ' + res.status + ' from Yuanbao chat');
            return res;
          }
        const clone = res.clone();
        const parser = createYuanbaoStreamParser(emit);
        (async () => {
          try {
            const reader = clone.body.getReader();
            const dec = new TextDecoder();
            while (true) {
              const { done, value } = await reader.read();
              if (done) break;
              parser.pushChunk(dec.decode(value, { stream: true }));
            }
            parser.pushChunk(dec.decode());
            parser.finish();
          } catch (err) {
            if (!parser.isDoneEmitted() && !parser.isErrored()) {
              emit('error', '', String(err));
            }
          }
        })();
      }
      return res;
    };
  }

  // 2) Intercept XMLHttpRequest
  const origOpen = XMLHttpRequest.prototype.open;
  const origSend = XMLHttpRequest.prototype.send;

  XMLHttpRequest.prototype.open = function (method, url) {
    this.__wbMethod = method;
    this.__wbUrl = url;
    return origOpen.apply(this, arguments);
  };

  XMLHttpRequest.prototype.send = function () {
    if (isTargetRequest(this.__wbMethod, this.__wbUrl)) {
      const xhr = this;
      const emit = makeEmitter();
      const parser = createYuanbaoStreamParser(emit);
      let lastOffset = 0;

      const drain = () => {
        try {
          const text = typeof xhr.responseText === 'string' ? xhr.responseText : '';
          if (text.length > lastOffset) {
            const delta = text.slice(lastOffset);
            lastOffset = text.length;
            parser.pushChunk(delta);
          }
        } catch (_) {}
      };

      xhr.addEventListener('progress', drain);

      xhr.addEventListener('readystatechange', () => {
        if (xhr.readyState === 3) {
          drain();
        } else if (xhr.readyState === 4) {
          drain();
          if (parser.isErrored() || parser.isDoneEmitted()) return;
          if (xhr.status === 429) {
            emit('rate_limited', '', 'HTTP 429 from Yuanbao XHR');
          } else if (xhr.status >= 400) {
                const errBody = typeof xhr.responseText === 'string' ? xhr.responseText : '';
                if (isRateLimitText(errBody)) {
                  emit('rate_limited', '', 'HTTP ' + xhr.status + ': ' + errBody.slice(0, 200));
                } else {
                  emit('error', '', 'HTTP ' + xhr.status + ' from Yuanbao XHR');
                }
          } else if (xhr.status === 0) {
            emit('error', '', 'Yuanbao XHR connection closed unexpectedly');
          } else {
            parser.finish();
          }
        }
      });

      xhr.addEventListener('error', () => {
        if (!parser.isErrored() && !parser.isDoneEmitted()) {
          emit('error', '', 'Yuanbao XHR network error');
        }
      });

      xhr.addEventListener('abort', () => {
        if (!parser.isErrored() && !parser.isDoneEmitted()) {
          emit('error', '', 'Yuanbao XHR aborted');
        }
      });
    }
    return origSend.apply(this, arguments);
  };
})();
