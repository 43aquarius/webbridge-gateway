// Execution Context: MAIN world (page JavaScript context).
// Responsibilities: intercept window.fetch & XMLHttpRequest SSE streams and parse DeepSeek fragment patches.
(function () {
  if (typeof window !== 'undefined' && window.__wbDeepseekHookInstalled) return;
  if (typeof window !== 'undefined') window.__wbDeepseekHookInstalled = true;

  function isMetadataPath(path) {
    if (!path) return false;
    const p = String(path).toLowerCase();
    return (
      p.includes('status') ||
      p.includes('elapsed') ||
      p.includes('token') ||
      p.includes('_id') ||
      p.endsWith('/id') ||
      p.includes('inserted_at') ||
      p.includes('has_pending') ||
      p.includes('ban_edit') ||
      p.includes('ban_regenerate') ||
      p.includes('search_indexes') ||
      p.includes('results')
    );
  }

  function isMetadataValue(val) {
    if (typeof val !== 'string') return false;
    const t = val.trim();
    return t === 'FINISHED' || t === 'WIP' || t === 'INCOMPLETE' || t === 'READY';
  }

  function fragTypeToKind(fragType) {
    const t = String(fragType || '').toUpperCase();
    if (t === 'THINK' || t === 'REASONING') return 'thinking';
    if (t === 'RESPONSE' || t === 'TEXT') return 'text';
    return null;
  }

  function createDeepseekStreamParser(emit) {
    const fragments = []; // [{ id, type, sentLen }]
    let activeIdx = -1;
    let currentPath = '';
    let finished = false;
    let doneEmitted = false;
    let lineBuf = '';

    function emitDoneOnce() {
      if (doneEmitted) return;
      doneEmitted = true;
      emit('done', '');
    }

    function upsertFragment(frag) {
      if (!frag || typeof frag !== 'object') return;
      const fragId = frag.id !== undefined && frag.id !== null ? String(frag.id) : null;
      const fragType = typeof frag.type === 'string' ? frag.type.toUpperCase() : null;
      const content = typeof frag.content === 'string' ? frag.content : '';

      let idx = -1;
      if (fragId !== null) {
        idx = fragments.findIndex((f) => f.id === fragId);
      }
      if (idx === -1) {
        const entry = {
          id: fragId !== null ? fragId : 'idx_' + fragments.length,
          type: fragType || 'RESPONSE',
          sentLen: 0,
        };
        fragments.push(entry);
        idx = fragments.length - 1;
      } else if (fragType) {
        fragments[idx].type = fragType;
      }
      activeIdx = idx;

      const entry = fragments[idx];
      const kind = fragTypeToKind(entry.type);
      if (kind && content.length > entry.sentLen) {
        const delta = content.slice(entry.sentLen);
        entry.sentLen = content.length;
        if (delta) emit(kind, delta);
      }
    }

    function resolveFragIndex(path) {
      const m = /response\/fragments\/(-?\d+)(?:\/|$)/.exec(path);
      if (m) {
        const rawIdx = parseInt(m[1], 10);
        if (rawIdx < 0) {
          const idx = fragments.length + rawIdx;
          return idx >= 0 ? idx : activeIdx;
        }
        return rawIdx < fragments.length ? rawIdx : activeIdx;
      }
      return activeIdx;
    }

    function appendContentByPath(path, delta, op) {
      if (typeof delta !== 'string' || !delta) return;
      if (isMetadataPath(path)) return;
      const idx = resolveFragIndex(path);
      if (idx >= 0 && fragments[idx]) {
        const entry = fragments[idx];
        const kind = fragTypeToKind(entry.type);
        if (!kind) return;
        if (op === 'SET') {
          if (delta.length > entry.sentLen) {
            const diff = delta.slice(entry.sentLen);
            entry.sentLen = delta.length;
            if (diff) emit(kind, diff);
          }
        } else {
          entry.sentLen += delta.length;
          emit(kind, delta);
        }
      } else {
        if (path.toLowerCase().includes('think') || path.toLowerCase().includes('reasoning')) {
          emit('thinking', delta);
        } else if (path.toLowerCase().includes('content') || path === '') {
          if (!isMetadataValue(delta)) emit('text', delta);
        }
      }
    }

    function applyPatch(path, op, val) {
      if (typeof path === 'string' && path.length > 0) {
        currentPath = path;
      }
      const p = typeof path === 'string' ? path : currentPath;
      const opUpper = typeof op === 'string' ? op.toUpperCase() : '';

      if (p === 'response/status' && val === 'FINISHED') {
        finished = true;
        return;
      }
      if (isMetadataPath(p)) {
        return;
      }

      if (p === 'response/fragments' && Array.isArray(val)) {
        for (const frag of val) {
          upsertFragment(frag);
        }
        return;
      }

      if (p.startsWith('response/fragments/') && p.endsWith('/content') && typeof val === 'string') {
        appendContentByPath(p, val, opUpper || 'APPEND');
        return;
      }

      if (p.startsWith('response/fragments/') && p.endsWith('/type') && typeof val === 'string') {
        const idx = resolveFragIndex(p);
        if (idx >= 0 && fragments[idx]) {
          fragments[idx].type = val.toUpperCase();
        }
        return;
      }

      if (Array.isArray(val)) {
        for (const item of val) {
          if (!item || typeof item !== 'object') continue;
          if (typeof item.p === 'string') {
            applyPatch(item.p, item.o, item.v);
          } else if (typeof item.type === 'string' && ('content' in item || 'id' in item)) {
            upsertFragment(item);
          }
        }
        return;
      }

      if (val && typeof val === 'object' && val.response && Array.isArray(val.response.fragments)) {
        for (const frag of val.response.fragments) {
          upsertFragment(frag);
        }
        if (val.response.status === 'FINISHED') {
          finished = true;
        }
        return;
      }

      if (typeof val === 'string') {
        if (isMetadataValue(val)) return;
        appendContentByPath(p, val, opUpper || 'APPEND');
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

      if (obj.choices && obj.choices[0] && obj.choices[0].delta) {
        const d = obj.choices[0].delta;
        if (typeof d.reasoning_content === 'string' && d.reasoning_content) {
          emit('thinking', d.reasoning_content);
        }
        if (typeof d.content === 'string' && d.content) {
          emit('text', d.content);
        }
        if (obj.choices[0].finish_reason === 'stop') {
          finished = true;
        }
        return;
      }

      if ('v' in obj || 'p' in obj) {
        applyPatch(obj.p, obj.o, obj.v);
      } else if (typeof window !== 'undefined' && window.__WB_DEBUG_SSE__) {
        emit('debug_sse', JSON.stringify({ provider: 'deepseek', sample: raw.slice(0, 400) }));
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
        emitDoneOnce();
      },
      isFinished() {
        return finished;
      },
      isDoneEmitted() {
        return doneEmitted;
      },
    };
  }

  if (typeof window !== 'undefined') {
    window.__wbCreateDeepseekParser = createDeepseekStreamParser;
  }
  if (typeof module !== 'undefined' && module.exports) {
    module.exports = { createDeepseekStreamParser };
  }
  if (typeof window === 'undefined') return;

  function isTargetRequest(method, url) {
    return String(method || 'GET').toUpperCase() === 'POST' && String(url || '').includes('/api/v0/chat/completion');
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
          emit('rate_limited', '', 'HTTP 429 from DeepSeek completion');
          return res;
        }
        if (!res.ok || !res.body) {
          emit('error', '', 'HTTP ' + res.status);
          return res;
        }
        const clone = res.clone();
        const parser = createDeepseekStreamParser(emit);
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
            if (!parser.isDoneEmitted()) emit('error', '', String(err));
          }
        })();
      }
      return res;
    };
  }

  // 2) 拦截 XMLHttpRequest（DeepSeek 网页版实际走 XHR）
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
      const parser = createDeepseekStreamParser(emit);
      let lastOffset = 0;
      let errored = false;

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
          if (errored || parser.isDoneEmitted()) return;
          if (xhr.status === 429) {
            errored = true;
            emit('rate_limited', '', 'HTTP 429 from DeepSeek XHR completion');
          } else if (xhr.status >= 400) {
            errored = true;
            emit('error', '', 'HTTP ' + xhr.status + ' from DeepSeek XHR completion');
          } else if (xhr.status === 0 && !parser.isFinished()) {
            errored = true;
            emit('error', '', 'DeepSeek XHR connection closed unexpectedly');
          } else {
            parser.finish();
          }
        }
      });

      xhr.addEventListener('error', () => {
        if (!errored && !parser.isDoneEmitted()) {
          errored = true;
          emit('error', '', 'DeepSeek XHR network error');
        }
      });

      xhr.addEventListener('abort', () => {
        if (!errored && !parser.isDoneEmitted()) {
          errored = true;
          emit('error', '', 'DeepSeek XHR aborted');
        }
      });
    }
    return origSend.apply(this, arguments);
  };
})();
