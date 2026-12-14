// Execution Context: MAIN world (page JavaScript context).
// Tier 2 Generic SSE sniffer template: customize URL_MATCH and extractText() for your target site.
(function () {
  if (typeof window === 'undefined' || window.__wbTemplateHookInstalled) return;
  window.__wbTemplateHookInstalled = true;

  const URL_MATCH = /\/api\/.*chat|completion/i;

  function extractText(obj) {
    if (!obj || typeof obj !== 'object') return '';
    if (obj.choices && obj.choices[0] && obj.choices[0].delta) {
      return obj.choices[0].delta.content || '';
    }
    return obj.text || obj.content || obj.msg || '';
  }

  function makeEmitter() {
    const turnId = window.__WB_ACTIVE_TURN_ID__ || '';
    const eventName = window.__WB_CHANNEL_EVENT__;
    let seq = 1;
    return function emit(kind, text, error) {
      if (!eventName || !turnId) return;
      window.dispatchEvent(
        new CustomEvent(eventName, {
          detail: { turn_id: turnId, seq: seq++, kind, text: text || '', error: error || '' },
        })
      );
    };
  }

  const origFetch = window.fetch;
  if (typeof origFetch === 'function') {
    window.fetch = async function (input, init) {
      const url = typeof input === 'string' ? input : (input && input.url) || '';
      const method = (init && init.method) || (input && input.method) || 'GET';
      const res = await origFetch.apply(this, arguments);
      if (String(method).toUpperCase() === 'POST' && URL_MATCH.test(url)) {
        const emit = makeEmitter();
        if (res.status === 429) {
          emit('rate_limited', '', 'HTTP 429');
          return res;
        }
        if (!res.ok || !res.body) {
          emit('error', '', 'HTTP ' + res.status);
          return res;
        }
        const clone = res.clone();
        (async () => {
          try {
            const reader = clone.body.getReader();
            const dec = new TextDecoder();
            let buf = '';
            while (true) {
              const { done, value } = await reader.read();
              if (done) break;
              buf += dec.decode(value, { stream: true });
              const lines = buf.split('\n');
              buf = lines.pop() || '';
              for (const line of lines) {
                const t = line.replace(/\r$/, '');
                if (!t.startsWith('data:')) continue;
                const raw = t.slice(5).trim();
                if (!raw) continue;
                if (raw === '[DONE]') {
                  emit('done', '');
                  return;
                }
                try {
                  const obj = JSON.parse(raw);
                  const text = extractText(obj);
                  if (text) emit('text', text);
                } catch (_) {}
              }
            }
            emit('done', '');
          } catch (err) {
            emit('error', '', String(err));
          }
        })();
      }
      return res;
    };
  }
})();
