// Execution Context: injected alongside hook.js in the page DOM world (compatible with isolated world).
// Responsibilities: DOM focus, submit fallback, stop, new chat, attachment readiness,
// and web UI model + thinking/effort switching for Doubao (doubao.com).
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
      'textarea[data-testid="chat_input_input"]',
      'textarea[placeholder*="豆包"]',
      'textarea[placeholder*="发消息"]',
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
    if (ds === 'on' || ds === 'checked' || ds === 'active' || ds === 'selected') return true;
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
    if (typeof window.__wbEnsureDoubaoHook === 'function') window.__wbEnsureDoubaoHook();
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
    if (typeof window.__wbEnsureDoubaoHook === 'function') window.__wbEnsureDoubaoHook();
    const directSelectors = [
      '#flow-end-msg-send',
      '[data-testid="chat_input_send_button"]',
      'button[class*="send-btn"]',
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
      if (label === '发送' || label === 'send') {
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
    const direct = document.querySelector('[data-testid="chat_input_local_break_button"]');
    if (direct && isVisible(direct)) {
      direct.click();
      return true;
    }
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
    const direct = document.querySelector('[data-testid="create_conversation_button"]');
    if (direct && isVisible(direct)) {
      direct.click();
      return true;
    }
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

  async function selectDoubaoModeMenu(trigger, keywords) {
    openRadixMenu(trigger);
    await sleep(250);
    const menus = document.querySelectorAll('[role="menu"], [role="listbox"], [data-radix-popper-content-wrapper]');
    let matched = null;
    for (const menu of menus) {
      if (!isVisible(menu)) continue;
      const items = menu.querySelectorAll('[role="menuitem"], [role="option"], [role="radio"], button, div[role="button"], li, div');
      for (const item of items) {
        if (!isVisible(item) || item === trigger) continue;
        // Prefer leaf/small clickable items rather than the entire menu wrapper
        if (item.children && item.children.length > 4) continue;
        const lbl = getLabel(item).toLowerCase();
        if (!lbl || lbl.length > 48) continue;
        if (keywords.some((k) => lbl === k || lbl.startsWith(k))) {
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

  // Switch Doubao web UI model and thinking/effort mode (best-effort, idempotent).
  window.__wbConfigureModelAndEffort = async function (opts) {
    const res = { ok: true, model_applied: false, effort_applied: false, detail: [] };
    if (!opts || typeof opts !== 'object') return res;

    // 1) Switch explicit model if requested
    const actionModelBtn = document.querySelector('[data-testid="chat_input_action_model"]');
    if (opts.model && String(opts.model).trim()) {
      const target = String(opts.model).trim().toLowerCase();
      let trigger = isVisible(actionModelBtn) ? actionModelBtn : null;
      if (!trigger) {
        for (const el of document.querySelectorAll('button, div[role="button"]')) {
          if (!isVisible(el)) continue;
          const lbl = getLabel(el);
          if (lbl && lbl.length <= 32 && /豆包|doubao|deepseek|超能|专家|seed/i.test(lbl)) {
            trigger = el;
            break;
          }
        }
      }
      if (trigger) {
        const curLbl = getLabel(trigger).toLowerCase();
        if (curLbl.includes(target)) {
          res.model_applied = true;
          res.current_model = getLabel(trigger);
          res.detail.push('model already matched');
        } else {
          const picked = await selectDoubaoModeMenu(trigger, [target]);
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

    // 2) Switch thinking / reasoning effort
    const effort = opts.effort ? String(opts.effort).trim().toLowerCase() : '';
    const wantThinking =
      typeof opts.thinking === 'boolean'
        ? opts.thinking
        : effort
        ? effort !== 'none' && effort !== 'off'
        : null;

    if (wantThinking !== null) {
      // Primary: Doubao's `[data-testid="chat_input_action_model"]` menu ("快速" vs "专家" / "思考")
      if (isVisible(actionModelBtn)) {
        const curLbl = getLabel(actionModelBtn).toLowerCase();
        const modeMap = {
          none: ['快速', '极速'],
          low: ['快速', '极速'],
          medium: ['思考', '均衡', '专家'],
          high: ['专家', '深度思考', '深度', '思考'],
          max: ['专家', '超能', '深度思考'],
        };
        const keywords = modeMap[effort] || (wantThinking ? ['专家', '深度思考', '思考'] : ['快速', '极速']);
        if (keywords.some((k) => curLbl === k || curLbl.includes(k))) {
          res.effort_applied = true;
          res.thinking_enabled = wantThinking;
          res.detail.push('mode already matched: ' + getLabel(actionModelBtn));
        } else {
          const picked = await selectDoubaoModeMenu(actionModelBtn, keywords);
          if (picked) {
            res.effort_applied = true;
            res.thinking_enabled = wantThinking;
            res.detail.push('switched mode to ' + picked);
          } else {
            res.detail.push('mode menu option not found for ' + (effort || wantThinking));
          }
        }
      } else {
        // Fallback: legacy 深度思考 toggle button
        const btns = document.querySelectorAll('button, div[role="button"], span[role="button"]');
        let thinkBtn = null;
        for (const el of btns) {
          if (!isVisible(el)) continue;
          const lbl = getLabel(el).toLowerCase();
          if (!lbl || lbl.length > 24) continue;
          if (lbl.includes('深度思考') || lbl === '思考' || lbl === 'deep think' || lbl === 'thinking') {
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
        } else {
          res.detail.push('thinking toggle not found');
        }
      }
    }

    res.detail = res.detail.join('; ');
    return res;
  };
})();
