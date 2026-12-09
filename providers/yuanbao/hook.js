(function () {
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

  function createYuanbaoStreamParser(emit) {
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
            if (item && item.type === 'text' && typeof item.msg === 'string' && item.msg) {
              if (!CONTROL_LINE_RE.test(item.msg.trim())) {
                emit('thinking', item.msg);
              }
            }
          }
        }
        return;
      }

      if (t === 'text' || t === 'answer' || t === 'content') {
        const text =
          typeof obj.msg === 'string'
            ? obj.msg
            : typeof obj.content === 'string'
            ? obj.content
            : typeof obj.text === 'string'
            ? obj.text
            : '';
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
    window.__wbCreateYuanbaoParser = createYuanbaoStreamParser;
    window.__wbIsYuanbaoChatUrl = isYuanbaoChatUrl;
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

  // 1) 拦截 window.fetch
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

  // 2) 拦截 XMLHttpRequest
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
            emit('error', '', 'HTTP ' + xhr.status + ' from Yuanbao XHR');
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
