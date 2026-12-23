// Execution Context: MAIN world (page JavaScript context).
// Responsibilities: intercept window.fetch & XMLHttpRequest SSE streams for Qwen Web
// (both qianwen.com / tongyi.aliyun.com `/dialog/conversation` and chat.qwen.ai `/api/v2/chat/completions`).
(function () {
  if (typeof window !== 'undefined' && window.__wbQwenHookInstalled) return;
  if (typeof window !== 'undefined') window.__wbQwenHookInstalled = true;

  function isQwenChatUrl(url) {
    if (!url) return false;
    const raw = String(url);
    return (
      /\/api\/(?:v\d+\/)?chat\/completions\b/i.test(raw) ||
      /\/dialog\/conversation\b/i.test(raw) ||
      /\/api\/v\d+\/dialog\/conversation\b/i.test(raw)
    );
  }

  function createQwenStreamParser(emit, options) {
    const debugUnknown = Boolean(
      (options && options.debugUnknown) ||
        (typeof window !== 'undefined' && window.__WB_DEBUG_SSE__)
    );
    let lineBuf = '';
    let doneEmitted = false;
    let errored = false;
    // Track cumulative lengths for qianwen.com/tongyi `contents[]` payloads
    const sentLengths = Object.create(null);

    function emitDoneOnce() {
      if (doneEmitted) return;
      doneEmitted = true;
      emit('done', '');
    }

    function emitErrorOnce(msg) {
      if (errored || doneEmitted) return;
      errored = true;
      emit('error', '', msg || 'Qwen stream error');
    }

    function emitCumulative(key, kind, fullText) {
      if (typeof fullText !== 'string' || !fullText) return;
      const prev = sentLengths[key] || 0;
      if (fullText.length > prev) {
        const delta = fullText.slice(prev);
        sentLengths[key] = fullText.length;
        if (delta) emit(kind, delta);
      }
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

      let obj;
      try {
        obj = JSON.parse(raw);
      } catch (_) {
        return;
      }
      if (!obj || typeof obj !== 'object') return;

      // Error envelope
      if (obj.error && typeof obj.error === 'object') {
        emitErrorOnce(obj.error.message || obj.error.code || JSON.stringify(obj.error));
        return;
      }
      if (obj.success === false && (obj.errorMsg || obj.errorCode || obj.message)) {
        emitErrorOnce(obj.errorMsg || obj.message || String(obj.errorCode));
        return;
      }

      // 1) chat.qwen.ai format: OpenAI-like choices[0].delta with optional `phase: "think" | "answer"`
      if (Array.isArray(obj.choices) && obj.choices[0]) {
        const ch = obj.choices[0];
        const d = ch.delta || ch.message || {};
        const phase = String(d.phase || '').toLowerCase();
        if (typeof d.reasoning_content === 'string' && d.reasoning_content) {
          emit('thinking', d.reasoning_content);
        }
        if (typeof d.content === 'string' && d.content) {
          if (phase === 'think' || phase === 'thinking' || phase === 'reasoning') {
            emit('thinking', d.content);
          } else {
            emit('text', d.content);
          }
        }
        const status = String(d.status || ch.finish_reason || '').toLowerCase();
        if (ch.finish_reason === 'stop' || ch.finish_reason === 'length') {
          emitDoneOnce();
        } else if (status === 'finished' && phase === 'answer') {
          emitDoneOnce();
        }
        return;
      }

      // 2) qianwen.com / tongyi.aliyun.com `/dialog/conversation` format: `contents[]`
      if (Array.isArray(obj.contents)) {
        for (let i = 0; i < obj.contents.length; i++) {
          const item = obj.contents[i];
          if (!item || typeof item !== 'object') continue;
          const ct = String(item.contentType || item.type || '').toLowerCase();
          const role = String(item.role || '').toLowerCase();
          if (role === 'user') continue;
          const text =
            typeof item.content === 'string'
              ? item.content
              : typeof item.text === 'string'
              ? item.text
              : '';
          if (!text) continue;
          const isIncremental = Boolean(item.incremental);
          const key = (item.id ? String(item.id) : 'idx_' + i) + ':' + ct;
          if (ct === 'think' || ct === 'thinking' || ct === 'reasoning' || ct === 'deep_think') {
            if (isIncremental) {
              emit('thinking', text);
            } else {
              emitCumulative(key, 'thinking', text);
            }
          } else if (ct === 'text' || ct === 'answer' || ct === 'markdown' || ct === '') {
            if (isIncremental) {
              emit('text', text);
            } else {
              emitCumulative(key, 'text', text);
            }
          }
        }
        const msgStatus = String(obj.msgStatus || obj.status || '').toLowerCase();
        if (msgStatus === 'finished' || msgStatus === 'done' || obj.stopReason === 'stop') {
          emitDoneOnce();
        }
        return;
      }

      // 3) Flat content/reasoning fallback
      if (typeof obj.reasoning_content === 'string' && obj.reasoning_content) {
        emit('thinking', obj.reasoning_content);
        return;
      }
      if (typeof obj.content === 'string' && obj.content) {
        emitCumulative('flat_text', 'text', obj.content);
        return;
      }

      if (debugUnknown) {
        emit('debug_sse', JSON.stringify({ provider: 'qwen', sample: raw.slice(0, 400) }));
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

  if (typeof window !== 'undefined') {
    window.__wbCreateQwenParser = createQwenStreamParser;
    window.__wbIsQwenChatUrl = isQwenChatUrl;
  }
  if (typeof module !== 'undefined' && module.exports) {
    module.exports = { createQwenStreamParser, isQwenChatUrl };
  }
  if (typeof window === 'undefined') return;

  function isTargetRequest(method, url) {
    return String(method || 'GET').toUpperCase() === 'POST' && isQwenChatUrl(url);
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
          emit('rate_limited', '', 'HTTP 429 from Qwen chat');
          return res;
        }
        if (!res.ok || !res.body) {
          emit('error', '', 'HTTP ' + res.status + ' from Qwen chat');
          return res;
        }
        const clone = res.clone();
        const parser = createQwenStreamParser(emit);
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
      const parser = createQwenStreamParser(emit);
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
            emit('rate_limited', '', 'HTTP 429 from Qwen XHR');
          } else if (xhr.status >= 400) {
            emit('error', '', 'HTTP ' + xhr.status + ' from Qwen XHR');
          } else if (xhr.status === 0) {
            emit('error', '', 'Qwen XHR connection closed unexpectedly');
          } else {
            parser.finish();
          }
        }
      });
      xhr.addEventListener('error', () => {
        if (!parser.isErrored() && !parser.isDoneEmitted()) {
          emit('error', '', 'Qwen XHR network error');
        }
      });
      xhr.addEventListener('abort', () => {
        if (!parser.isErrored() && !parser.isDoneEmitted()) {
          emit('error', '', 'Qwen XHR aborted');
        }
      });
    }
    return origSend.apply(this, arguments);
  };
})();
