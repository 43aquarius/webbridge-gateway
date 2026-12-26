// Execution Context: injected alongside hook.js in the page DOM world (compatible with isolated world).
// Responsibilities: DOM focus, submit fallback, stop, new chat, attachment readiness,
// and web UI model + thinking/effort switching for Qwen (qianwen.com / tongyi.aliyun.com / chat.qwen.ai).
(function () {
  function isVisible(el) {
    return !!(el && el.offsetWidth > 0 && el.offsetHeight > 0);
  }

  function sleep(ms) {
    return new Promise((resolve) => setTimeout(resolve, ms));
  }

  function getLabel(el) {
    return (
      el.getAttribute('aria-label') ||
      el.getAttribute('title') ||
      el.textContent ||
      ''
    )
      .replace(/\s+/g, ' ')
      .trim();
  }

  function findEditor() {
    const selectors = [
      'textarea#chat-input',
      'textarea[placeholder*="千问"]',
      'textarea[placeholder*="问"]',
      'textarea[placeholder*="Ask"]',
      'textarea[placeholder*="Message"]',
      'textarea',
      'div[contenteditable="true"][role="textbox"]',
      'div[contenteditable="true"]',
      '[role="textbox"]',
    ];
    for (const sel of selectors) {
      const nodes = document.querySelectorAll(sel);
      for (const el of nodes) {
        if (isVisible(el)) return el;
      }
    }
    return null;
  }

  function getEditorText(el) {
    if (!el) return '';
    if (el.tagName === 'TEXTAREA' || el.tagName === 'INPUT') {
      return String(el.value || '').trim();
    }
    return String(el.innerText || el.textContent || '').trim();
  }

  function isToggleActive(el) {
    if (!el) return false;
    if (el.getAttribute('aria-pressed') === 'true') return true;
    if (el.getAttribute('aria-checked') === 'true') return true;
    const ds = String(el.getAttribute('data-state') || '').toLowerCase();
    if (ds === 'on' || ds === 'checked' || ds === 'active' || ds === 'open') return true;
    if (el.getAttribute('data-selected') === 'true' || el.getAttribute('data-active') === 'true') {
      return true;
    }
    const cls = String(el.className || '').toLowerCase();
    if (/(?:^|[\s_-])(active|selected|checked|is-active|enabled)(?:$|[\s_-])/.test(cls)) {
      return true;
    }
    return false;
  }

  function isButtonEnabled(el) {
    if (!isVisible(el)) return false;
    if (el.disabled) return false;
    if (el.getAttribute('aria-disabled') === 'true') return false;
    return true;
  }

  function clearEditor(el) {
    if (!el) return false;
    if (el.tagName === 'TEXTAREA' || el.tagName === 'INPUT') {
      const proto =
        el.tagName === 'TEXTAREA'
          ? window.HTMLTextAreaElement && window.HTMLTextAreaElement.prototype
          : window.HTMLInputElement && window.HTMLInputElement.prototype;
      const setter = proto && Object.getOwnPropertyDescriptor(proto, 'value');
      if (setter && typeof setter.set === 'function') {
        setter.set.call(el, '');
      } else {
        el.value = '';
      }
      el.dispatchEvent(new Event('input', { bubbles: true }));
      return true;
    }
    el.focus();
    try {
      const sel = window.getSelection();
      if (sel) {
        const range = document.createRange();
        range.selectNodeContents(el);
        sel.removeAllRanges();
        sel.addRange(range);
        document.execCommand('delete', false, null);
      }
    } catch (_) {}
    return true;
  }

  window.__wbFocusInput = function () {
    if (typeof window.__wbEnsureQwenHook === 'function') window.__wbEnsureQwenHook();
    const el = findEditor();
    if (!el) return false;
    el.scrollIntoView({ block: 'center', behavior: 'instant' });
    el.focus();
    return true;
  };

  window.__wbClearInput = function () {
    const el = findEditor();
    if (!el) return false;
    if (getEditorText(el).length === 0) return true;
    return clearEditor(el);
  };

  window.__wbSubmitInput = function () {
    if (typeof window.__wbEnsureQwenHook === 'function') window.__wbEnsureQwenHook();
    const directSelectors = [
      'button[aria-label="发送消息"]',
      'button[aria-label="发送"]',
      'button#send-message-button',
      'button[data-testid*="send"]',
      'button[class*="send"]',
      'div[class*="operateBtn"]',
      'div[class*="sendBtn"]',
    ];
    for (const sel of directSelectors) {
      const el = document.querySelector(sel);
      if (isVisible(el) && !el.disabled) {
        el.click();
        return true;
      }
    }
    const btns = document.querySelectorAll('button, div[role="button"]');
    for (const el of btns) {
      if (!isVisible(el) || el.disabled) continue;
      const label = getLabel(el).toLowerCase();
      if (label === '发送' || label === '发送消息' || label === 'send' || label === 'send message') {
        el.click();
        return true;
      }
    }
    return false;
  };

  window.__wbIsInputEmpty = function () {
    const el = findEditor();
    if (!el) return true;
    return getEditorText(el).length === 0;
  };

  window.__wbIsChatReady = function () {
    const el = findEditor();
    return Boolean(el && isVisible(el));
  };

  window.__wbClickStop = function () {
    const btns = document.querySelectorAll('button, div[role="button"]');
    for (const el of btns) {
      if (!isVisible(el)) continue;
      const label = getLabel(el).toLowerCase();
      if (label.includes('停止') || label.includes('暂停') || label.includes('stop')) {
        el.click();
        return true;
      }
    }
    return false;
  };

  window.__wbWaitAttachmentReady = function (filename) {
    const bodyText = (document.body && document.body.innerText) || '';
    if (/上传中|解析中|读取中|uploading|parsing/i.test(bodyText)) return false;
    const rawName = String(filename || '').trim();
    const stemName = rawName.replace(/\.[^./\\]+$/, '');
    if (rawName && (bodyText.includes(rawName) || (stemName && bodyText.includes(stemName)))) {
      return true;
    }
    const chips = document.querySelectorAll('[class*="file"], [class*="attachment"], [class*="upload"]');
    return chips.length > 0;
  };

  window.__wbNewChat = function () {
    const btns = document.querySelectorAll('button, div[role="button"], a');
    for (const el of btns) {
      if (!isVisible(el)) continue;
      const label = getLabel(el).toLowerCase();
      if (
        label === '新对话' ||
        label === '新建对话' ||
        label === '开启新对话' ||
        label === 'new chat'
      ) {
        el.click();
        return true;
      }
    }
    return false;
  };

  function openRadixMenu(el) {
    if (!el) return;
    try {
      el.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true }));
    } catch (_) {}
    try {
      el.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, cancelable: true }));
    } catch (_) {}
    el.click();
  }

  function findQwenModelTrigger() {
    // 1) Top header dialog trigger on qianwen.com (e.g., "Qwen-快速", "Qwen3.8-Flash")
    // Explicitly skip sidebar footer account buttons (e.g., "Qwen6641" near bottom of viewport).
    const maxHeaderY = Math.min(180, (window.innerHeight || 900) * 0.25);
    for (const el of document.querySelectorAll('[aria-haspopup="dialog"], [aria-haspopup="menu"], [aria-haspopup="listbox"]')) {
      if (!isVisible(el)) continue;
      const r = el.getBoundingClientRect();
      if (r.y > maxHeaderY) continue;
      const lbl = getLabel(el);
      if (lbl && lbl.length <= 48 && /qwen|千问|qwq|通义|快速|思考|max|plus|turbo|flash|coder|vl/i.test(lbl)) {
        return el;
      }
    }
    const triggerSelectors = [
      '[data-testid*="model"]',
      'button[class*="model"]',
      'div[role="button"][class*="model"]',
    ];
    for (const sel of triggerSelectors) {
      for (const el of document.querySelectorAll(sel)) {
        if (!isVisible(el)) continue;
        const r = el.getBoundingClientRect();
        if (r.y > (window.innerHeight || 900) - 120 && r.x < 280) continue;
        const lbl = getLabel(el);
        if (lbl && lbl.length <= 48 && /qwen|千问|qwq|通义|max|plus|turbo|flash|coder|vl/i.test(lbl)) {
          return el;
        }
      }
    }
    return null;
  }

  async function selectQwenModelOption(trigger, matchFn) {
    openRadixMenu(trigger);
    await sleep(250);
    const containers = document.querySelectorAll('[role="dialog"], [role="menu"], [role="listbox"], [data-radix-popper-content-wrapper]');
    let matched = null;
    for (const box of containers) {
      if (!isVisible(box)) continue;
      const items = box.querySelectorAll('div[class*="cursor-pointer"], [role="menuitem"], [role="option"], [role="radio"], button, li');
      for (const item of items) {
        if (!isVisible(item) || item === trigger) continue;
        const lbl = getLabel(item);
        if (!lbl || lbl.length > 140) continue;
        // Skip account menu items
        if (/退出登录|浅色模式|深色模式|客服中心/.test(lbl)) continue;
        if (matchFn(lbl.toLowerCase(), lbl)) {
          matched = item;
          break;
        }
      }
      if (matched) break;
    }
    if (matched) {
      matched.click();
      await sleep(150);
      return getLabel(matched);
    }
    try {
      document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    } catch (_) {}
    return null;
  }

  // Switch Qwen web UI model and thinking/effort strength (best-effort, idempotent).
  window.__wbConfigureModelAndEffort = async function (opts) {
    const res = { ok: true, model_applied: false, effort_applied: false, detail: [] };
    if (!opts || typeof opts !== 'object') return res;

    // 1) Switch explicit model if requested
    if (opts.model && String(opts.model).trim()) {
      const target = String(opts.model).trim().toLowerCase();
      const trigger = findQwenModelTrigger();
      if (trigger) {
        const curLbl = getLabel(trigger).toLowerCase();
        if (curLbl.includes(target)) {
          res.model_applied = true;
          res.current_model = getLabel(trigger);
          res.detail.push('model already matched');
        } else {
          const picked = await selectQwenModelOption(trigger, (low) => low.includes(target));
          if (picked) {
            res.model_applied = true;
            res.current_model = picked;
            res.detail.push('switched model to ' + picked);
          } else {
            res.detail.push('model option not found: ' + opts.model);
          }
        }
      } else {
        res.detail.push('model selector not found');
      }
    }

    // 2) Switch thinking / reasoning effort if requested
    const effort = opts.effort ? String(opts.effort).trim().toLowerCase() : '';
    const wantThinking =
      typeof opts.thinking === 'boolean'
        ? opts.thinking
        : effort
        ? effort !== 'none' && effort !== 'off'
        : null;

    if (wantThinking !== null) {
      // Look for a dedicated Deep Thinking toggle (NOT "思考研究", which is multi-minute Deep Research on qianwen.com)
      const btns = document.querySelectorAll('button, div[role="button"], span[role="button"]');
      let thinkBtn = null;
      for (const el of btns) {
        if (!isVisible(el)) continue;
        const lbl = getLabel(el).toLowerCase();
        if (!lbl || lbl.length > 24) continue;
        if (lbl.includes('深度思考') || lbl === '思考' || lbl === 'thinking' || lbl === 'think') {
          thinkBtn = el;
          break;
        }
      }
      if (thinkBtn) {
        const active = isToggleActive(thinkBtn);
        if (active !== wantThinking) {
          thinkBtn.click();
          await sleep(120);
        }
        res.effort_applied = true;
        res.thinking_enabled = wantThinking;
        res.detail.push('thinking=' + wantThinking);
      } else if (!opts.model) {
        // On qianwen.com where there is no separate 深度思考 toggle, map effort to the header model dialog:
        // none/low -> Qwen-快速; medium/high/max -> reasoning-capable model (e.g. 思考 / 推理 / Qwen3.8-Flash / Qwen3 / Max)
        const trigger = findQwenModelTrigger();
        if (trigger) {
          const curLbl = getLabel(trigger).toLowerCase();
          const wantFast = !wantThinking || effort === 'low';
          const isFastNow = curLbl.includes('快速') || curLbl.includes('turbo');
          if (wantFast && isFastNow) {
            res.effort_applied = true;
            res.thinking_enabled = false;
            res.detail.push('already fast model: ' + getLabel(trigger));
          } else if (!wantFast && !isFastNow) {
            res.effort_applied = true;
            res.thinking_enabled = true;
            res.detail.push('already reasoning model: ' + getLabel(trigger));
          } else {
            const picked = await selectQwenModelOption(trigger, (low) =>
              wantFast
                ? low.includes('快速') || low.includes('turbo')
                : (low.includes('推理') || low.includes('思考') || low.includes('flash') || low.includes('qwen3') || low.includes('max')) &&
                  !low.includes('qwen-快速')
            );
            if (picked) {
              res.effort_applied = true;
              res.thinking_enabled = !wantFast;
              res.current_model = picked;
              res.detail.push('switched effort model to ' + picked);
            } else {
              res.detail.push('effort model option not found');
            }
          }
        } else {
          res.detail.push('thinking toggle not found');
        }
      }
    }

    res.detail = res.detail.join('; ');
    return res;
  };
})();
