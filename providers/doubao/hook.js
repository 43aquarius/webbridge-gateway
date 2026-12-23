// Execution Context: MAIN world (page JavaScript context).
// Responsibilities: intercept window.fetch & XMLHttpRequest SSE streams for Doubao Web
// (`/samantha/chat/completion`, `/alice/chat/completion`), parsing 3-layer nested SSE frames.
(function () {
  if (typeof window !== 'undefined' && window.__wbDoubaoHookInstalled) return;
  if (typeof window !== 'undefined') window.__wbDoubaoHookInstalled = true;

  function isDoubaoChatUrl(url) {
    if (!url) return false;
    const raw = String(url);
    return (
      /\/samantha\/chat\/completion\b/i.test(raw) ||
      /\/alice\/chat\/completion\b/i.test(raw)
    );
  }

  function safeJsonParse(v) {
    if (typeof v !== 'string') return v;
    const t = v.trim();
    if (!t || (t[0] !== '{' && t[0] !== '[')) return null;
    try {
      return JSON.parse(t);
    } catch (_) {
      return null;
    }
  }

  function createDoubaoStreamParser(emit, options) {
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
      emit('error', '', msg || 'Doubao stream error');
    }

    function emitFromContentObj(contentObj, contentType) {
      if (!contentObj || typeof contentObj !== 'object') return false;
      let emitted = false;

      // Thinking fields
      const thinkText =
        typeof contentObj.thinking === 'string'
          ? contentObj.thinking
          : typeof contentObj.reasoning_content === 'string'
          ? contentObj.reasoning_content
          : typeof contentObj.think === 'string'
          ? contentObj.think
          : '';
      if (thinkText) {
        emit('thinking', thinkText);
        emitted = true;
      }

      // Text field (if content_type === 2008, treat `text` as thinking)
      if (typeof contentObj.text === 'string' && contentObj.text) {
        if (contentType === 2008) {
          emit('thinking', contentObj.text);
        } else {
          emit('text', contentObj.text);
        }
        emitted = true;
      }

      // Structured `blocks[]` (Doubao newer rich block format)
      if (Array.isArray(contentObj.blocks)) {
        for (const blk of contentObj.blocks) {
          if (!blk || typeof blk !== 'object') continue;
          const btype = Number(blk.block_type || 0);
          const bc = blk.content && typeof blk.content === 'object' ? blk.content : {};
          if (bc.thinking_block && typeof bc.thinking_block.text === 'string' && bc.thinking_block.text) {
            emit('thinking', bc.thinking_block.text);
            emitted = true;
          } else if (bc.text_block && typeof bc.text_block.text === 'string' && bc.text_block.text) {
            emit(btype === 10040 || contentType === 2008 ? 'thinking' : 'text', bc.text_block.text);
            emitted = true;
          } else if (typeof blk.text === 'string' && blk.text) {
            emit(contentType === 2008 ? 'thinking' : 'text', blk.text);
            emitted = true;
          }
        }
      }

      return emitted;
    }

    function processPatchOps(patchOps) {
      if (!Array.isArray(patchOps)) return false;
      let emitted = false;
      for (const op of patchOps) {
        if (!op || typeof op !== 'object') continue;
        const val = op.patch_value;
        if (!val || typeof val !== 'object') continue;
        const parsed = typeof val.content_block === 'string' ? safeJsonParse(val.content_block) : val.content_block;
        if (Array.isArray(parsed)) {
          for (const blk of parsed) {
            if (emitFromContentObj({ blocks: [blk] }, 0)) emitted = true;
          }
        } else if (parsed && typeof parsed === 'object') {
          if (emitFromContentObj(parsed, 0)) emitted = true;
        }
        if (emitFromContentObj(val, 0)) emitted = true;
      }
      return emitted;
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

      const obj = safeJsonParse(raw);
      if (!obj || typeof obj !== 'object') return;

      const eventType = Number(obj.event_type || 0);
      if (eventType === 2003) {
        emitDoneOnce();
        return;
      }
      if (eventType === 2005) {
        const ed = safeJsonParse(obj.event_data) || {};
        emitErrorOnce(ed.message || ed.error_msg || obj.message || 'Doubao event_type=2005 error');
        return;
      }

      // Layer 2: `event_data` (usually JSON string)
      if (eventType === 2001 || obj.event_data !== undefined) {
        const ed = typeof obj.event_data === 'string' ? safeJsonParse(obj.event_data) : obj.event_data;
        if (!ed || typeof ed !== 'object') return;

        if (ed.is_finish === true && !ed.message && !ed.patch_op) {
          emitDoneOnce();
          return;
        }

        let handled = false;
        if (Array.isArray(ed.patch_op)) {
          handled = processPatchOps(ed.patch_op) || handled;
        }

        const msg = ed.message;
        if (msg && typeof msg === 'object') {
          const ct = Number(msg.content_type || 0);
          // Skip non-text search/suggestion cards unless they carry text/thinking
          if (typeof msg.content === 'string' && msg.content) {
            const inner = safeJsonParse(msg.content);
            if (inner && typeof inner === 'object') {
              handled = emitFromContentObj(inner, ct) || handled;
            } else if (ct === 2008) {
              emit('thinking', msg.content);
              handled = true;
            } else if (ct === 10000 || ct === 2001 || ct === 2071 || ct === 0) {
              emit('text', msg.content);
              handled = true;
            }
          } else if (msg.content && typeof msg.content === 'object') {
            handled = emitFromContentObj(msg.content, ct) || handled;
          }
        }

        if (ed.is_finish === true) {
          emitDoneOnce();
          return;
        }
        if (handled) return;
      }

      if (debugUnknown) {
        emit(
          'debug_sse',
          JSON.stringify({ provider: 'doubao', event_type: eventType || null, sample: raw.slice(0, 400) })
        );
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
    window.__wbCreateDoubaoParser = createDoubaoStreamParser;
    window.__wbIsDoubaoChatUrl = isDoubaoChatUrl;
  }
  if (typeof module !== 'undefined' && module.exports) {
    module.exports = { createDoubaoStreamParser, isDoubaoChatUrl };
  }
  if (typeof window === 'undefined') return;

  function isTargetRequest(method, url) {
    return String(method || 'GET').toUpperCase() === 'POST' && isDoubaoChatUrl(url);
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
          emit('rate_limited', '', 'HTTP 429 from Doubao chat');
          return res;
        }
        if (!res.ok || !res.body) {
          emit('error', '', 'HTTP ' + res.status + ' from Doubao chat');
          return res;
        }
        const clone = res.clone();
        const parser = createDoubaoStreamParser(emit);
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
      const parser = createDoubaoStreamParser(emit);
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
            emit('rate_limited', '', 'HTTP 429 from Doubao XHR');
          } else if (xhr.status >= 400) {
            emit('error', '', 'HTTP ' + xhr.status + ' from Doubao XHR');
          } else if (xhr.status === 0) {
            emit('error', '', 'Doubao XHR connection closed unexpectedly');
          } else {
            parser.finish();
          }
        }
      });
      xhr.addEventListener('error', () => {
        if (!parser.isErrored() && !parser.isDoneEmitted()) {
          emit('error', '', 'Doubao XHR network error');
        }
      });
      xhr.addEventListener('abort', () => {
        if (!parser.isErrored() && !parser.isDoneEmitted()) {
          emit('error', '', 'Doubao XHR aborted');
        }
      });
    }
    return origSend.apply(this, arguments);
  };
})();
