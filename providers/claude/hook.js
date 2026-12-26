// Execution Context: MAIN world (requires patching window.fetch to intercept Claude Web SSE).
// Responsibilities: intercept POST /api/organizations/.../chat_conversations/.../(completion|retry_completion),
// parse Anthropic SSE events (thinking_delta / text_delta / message_stop / error), detect stop requests
// and rate-limit messages, and relay envelopes to the isolated bridge.
(function () {
  const CHANNEL_EVENT = window.__WB_CHANNEL_EVENT__;
  const STREAM_PATH_RE = /\/api\/organizations\/[^/]+\/chat_conversations\/[^/]+\/(?:completion|retry_completion)\/?$/i;
  const STOP_PATH_RE = /\/api\/organizations\/[^/]+\/chat_conversations\/[^/]+\/stop_response\/?$/i;
  const RATE_LIMIT_RE = /rate_limit|rate limit|too many requests|usage limit|message limit|overloaded|try again later|请求过于频繁|频率过快/i;

  function makeEmitter(turnId) {
    let seq = 0;
    let terminated = false;
    return {
      isTerminated() {
        return terminated;
      },
      emit(kind, text, error, extra) {
        if (terminated) return;
        if (
          kind === 'done' ||
          kind === 'stopped' ||
          kind === 'error' ||
          kind === 'rate_limited' ||
          kind === 'human_check'
        ) {
          terminated = true;
        }
        seq += 1;
        const detail = Object.assign(
          {
            turn_id: turnId,
            seq,
            kind,
            text: text || '',
            error: error || '',
          },
          extra || {}
        );
        window.dispatchEvent(new CustomEvent(CHANNEL_EVENT, { detail }));
      },
    };
  }

  function isRateLimitText(msg) {
    return Boolean(msg && RATE_LIMIT_RE.test(String(msg)));
  }

  function resolveRequestMeta(input, init) {
    const url = typeof input === 'string' ? input : (input && input.url) || '';
    const method = String(
      (init && init.method) || (input && typeof input === 'object' && input.method) || 'GET'
    ).toUpperCase();
    return { url, method };
  }

  function matchPath(url, re) {
    try {
      const u = new URL(url, location.origin);
      return re.test(u.pathname);
    } catch (_) {
      return re.test(url);
    }
  }

  function createClaudeStreamParser(emitter) {
    let sawOutput = false;
    let userStopped = false;
    let currentEvent = '';
    let inputTokens = null;
    let outputTokens = null;

    function emitDelta(kind, chunk) {
      if (!chunk || typeof chunk !== 'string') return;
      sawOutput = true;
      emitter.emit(kind, chunk, '');
    }

    function handlePayload(obj) {
      if (!obj || typeof obj !== 'object') return;
      const evType = obj.type || currentEvent;

      if (evType === 'error' || obj.error) {
        const errObj = obj.error || obj;
        const errMsg =
          typeof errObj === 'string'
            ? errObj
            : errObj.message || errObj.type || JSON.stringify(errObj);
        if (isRateLimitText(errMsg) || (errObj && errObj.type === 'rate_limit_error')) {
          emitter.emit('rate_limited', '', errMsg, { retry_after_secs: 60 });
        } else {
          emitter.emit('error', '', errMsg);
        }
        return;
      }

      if (evType === 'message_start' && obj.message && obj.message.usage) {
        const u = obj.message.usage;
        if (typeof u.input_tokens === 'number') inputTokens = u.input_tokens;
        if (typeof u.output_tokens === 'number') outputTokens = u.output_tokens;
        return;
      }

      if (evType === 'message_delta') {
        if (obj.usage && typeof obj.usage.output_tokens === 'number') {
          outputTokens = obj.usage.output_tokens;
        }
        if (obj.delta && obj.delta.stop_reason === 'stop_sequence' && userStopped) {
          emitter.emit('stopped', '', 'generation stopped');
        }
        return;
      }

      if (evType === 'content_block_delta' && obj.delta && typeof obj.delta === 'object') {
        const d = obj.delta;
        if (d.type === 'thinking_delta' && typeof d.thinking === 'string') {
          emitDelta('thinking', d.thinking);
        } else if (d.type === 'text_delta' && typeof d.text === 'string') {
          emitDelta('text', d.text);
        } else if (typeof d.text === 'string') {
          emitDelta('text', d.text);
        }
        return;
      }

      // Legacy / flat completion field fallback
      if (typeof obj.completion === 'string' && obj.completion.length > 0) {
        emitDelta('text', obj.completion);
      }

      if (evType === 'message_stop' || obj.stop_reason === 'stop_sequence' || obj.stop_reason === 'end_turn') {
        if (inputTokens !== null || outputTokens !== null) {
          emitter.emit('usage', '', '', {
            input_tokens: inputTokens !== null ? inputTokens : undefined,
            output_tokens: outputTokens !== null ? outputTokens : undefined,
          });
        }
        if (userStopped) {
          emitter.emit('stopped', '', 'generation stopped');
        } else if (sawOutput) {
          emitter.emit('done', '', '');
        } else {
          emitter.emit('error', '', 'claude stream finished with empty content');
        }
      }
    }

    return {
      markUserStopped() {
        userStopped = true;
      },
      feedLine(rawLine) {
        const line = rawLine.trim();
        if (!line) {
          currentEvent = '';
          return;
        }
        if (line.startsWith('event:')) {
          currentEvent = line.slice(6).trim();
          return;
        }
        if (!line.startsWith('data:')) return;
        const payload = line.slice(5).trim();
        if (!payload) return;
        if (payload === '[DONE]') {
          if (userStopped) {
            emitter.emit('stopped', '', 'generation stopped');
          } else if (sawOutput) {
            emitter.emit('done', '', '');
          } else {
            emitter.emit('error', '', 'claude stream ended with [DONE] and no content');
          }
          return;
        }
        try {
          handlePayload(JSON.parse(payload));
        } catch (_) {}
      },
      finishEof() {
        if (emitter.isTerminated()) return;
        if (inputTokens !== null || outputTokens !== null) {
          emitter.emit('usage', '', '', {
            input_tokens: inputTokens !== null ? inputTokens : undefined,
            output_tokens: outputTokens !== null ? outputTokens : undefined,
          });
        }
        if (userStopped) {
          emitter.emit('stopped', '', 'generation stopped');
        } else if (sawOutput) {
          emitter.emit('done', '', '');
        } else {
          emitter.emit('error', '', 'claude SSE stream ended unexpectedly without content');
        }
      },
    };
  }

  let activeParser = null;

  function installFetchHook() {
    if (window.fetch && window.fetch.__wbClaudeWrapped) return;
    const origFetch = window.fetch;
    if (typeof origFetch !== 'function') return;

    const wrapped = async function (input, init) {
      const { url, method } = resolveRequestMeta(input, init);
      if (method === 'POST' && matchPath(url, STOP_PATH_RE) && activeParser) {
        activeParser.markUserStopped();
      }

      const resp = await origFetch.apply(this, arguments);
      if (method !== 'POST' || !matchPath(url, STREAM_PATH_RE)) return resp;

      const turnId = window.__WB_ACTIVE_TURN_ID__;
      if (!turnId) return resp;

      const emitter = makeEmitter(turnId);
      if (resp.status === 429) {
        const retryAfter = Number(resp.headers.get('retry-after') || 0);
        emitter.emit('rate_limited', '', 'HTTP 429 rate limited by Claude', {
          retry_after_secs: retryAfter > 0 ? retryAfter : 60,
        });
        return resp;
      }
      if (resp.status === 401 || resp.status === 403) {
        emitter.emit('human_check', '', `HTTP ${resp.status} auth or Cloudflare check required`);
        return resp;
      }
      if (!resp.ok) {
        try {
          const clone = resp.clone();
          const bodyText = await clone.text();
          if (isRateLimitText(bodyText)) {
            emitter.emit('rate_limited', '', `HTTP ${resp.status}: ${bodyText.slice(0, 200)}`, {
              retry_after_secs: 60,
            });
          } else {
            emitter.emit('error', '', `HTTP ${resp.status}: ${bodyText.slice(0, 200)}`);
          }
        } catch (_) {
          emitter.emit('error', '', `HTTP ${resp.status} from Claude completion endpoint`);
        }
        return resp;
      }

      const ct = (resp.headers.get('content-type') || '').toLowerCase();
      if (!ct.includes('text/event-stream')) {
        return resp;
      }

      const parser = createClaudeStreamParser(emitter);
      activeParser = parser;

      const clone = resp.clone();
      (async () => {
        try {
          const reader = clone.body.getReader();
          const decoder = new TextDecoder();
          let buf = '';
          while (true) {
            const { value, done } = await reader.read();
            if (done) break;
            buf += decoder.decode(value, { stream: true });
            const lines = buf.split('\n');
            buf = lines.pop() || '';
            for (const line of lines) {
              parser.feedLine(line);
            }
          }
          if (buf.trim()) {
            parser.feedLine(buf);
          }
          parser.finishEof();
        } catch (err) {
          if (!emitter.isTerminated()) {
            const msg = String((err && err.message) || err || 'stream read failed');
            if (/abort/i.test(msg)) {
              emitter.emit('stopped', '', msg);
            } else {
              emitter.emit('error', '', msg);
            }
          }
        } finally {
          if (activeParser === parser) activeParser = null;
        }
      })();

      return resp;
    };

    wrapped.__wbClaudeWrapped = true;
    window.fetch = wrapped;
  }

  window.__wbEnsureClaudeHook = installFetchHook;
  window.__wbCreateClaudeStreamParser = createClaudeStreamParser;
  if (!window.__wbClaudeHookInstalled) {
    window.__wbClaudeHookInstalled = true;
    installFetchHook();
  }
})();
