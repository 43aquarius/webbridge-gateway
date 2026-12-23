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
      const el = document.querySelector(sel);
      if (isVisible(el)) return el;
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

  window.__wbFocusInput = function () {
    const el = findEditor();
    if (!el) return false;
    el.scrollIntoView({ block: 'center', behavior: 'instant' });
    el.focus();
    return true;
  };

  window.__wbSubmitInput = function () {
    const directSelectors = [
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

  // Switch Qwen web UI model and thinking/effort strength (best-effort, idempotent).
  window.__wbConfigureModelAndEffort = async function (opts) {
    const res = { ok: true, model_applied: false, effort_applied: false, detail: [] };
    if (!opts || typeof opts !== 'object') return res;

    // 1) Switch model if requested
    if (opts.model && String(opts.model).trim()) {
      const target = String(opts.model).trim().toLowerCase();
      const triggerSelectors = [
        '[data-testid*="model"]',
        'button[class*="model"]',
        'div[role="button"][class*="model"]',
        'button[aria-haspopup="menu"]',
        'button[aria-haspopup="listbox"]',
      ];
      let trigger = null;
      for (const sel of triggerSelectors) {
        for (const el of document.querySelectorAll(sel)) {
          if (!isVisible(el)) continue;
          const lbl = getLabel(el);
          if (lbl && lbl.length <= 48 && /qwen|千问|qwq|通义|max|plus|turbo|coder|vl/i.test(lbl)) {
            trigger = el;
            break;
          }
        }
        if (trigger) break;
      }
      if (!trigger) {
        for (const el of document.querySelectorAll('button, div[role="button"]')) {
          if (!isVisible(el)) continue;
          const lbl = getLabel(el);
          if (lbl && lbl.length <= 36 && /qwen\d?|千问|qwq/i.test(lbl)) {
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
          trigger.click();
          await sleep(180);
          const items = document.querySelectorAll(
            '[role="menuitem"], [role="option"], li, button, div[role="button"]'
          );
          let matched = null;
          for (const item of items) {
            if (!isVisible(item) || item === trigger) continue;
            const lbl = getLabel(item);
            if (!lbl || lbl.length > 80) continue;
            if (lbl.toLowerCase().includes(target)) {
              matched = item;
              break;
            }
          }
          if (matched) {
            matched.click();
            await sleep(120);
            res.model_applied = true;
            res.current_model = getLabel(matched);
            res.detail.push('switched model to ' + res.current_model);
          } else {
            // Close dropdown if opened
            try {
              document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
            } catch (_) {}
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
      } else {
        res.detail.push('thinking toggle not found');
      }

      // If an explicit effort level menu is visible (low/medium/high), try to match it
      if (wantThinking && effort && ['low', 'medium', 'high', 'max'].includes(effort)) {
        const effortMap = {
          low: ['低', '快速', '轻度', 'low', 'fast'],
          medium: ['中', '均衡', '标准', 'medium', 'balanced'],
          high: ['高', '深度', '强', 'high', 'deep'],
          max: ['极高', '最强', '深度', '高', 'max', 'high'],
        };
        const keywords = effortMap[effort] || [];
        const candidates = document.querySelectorAll('[role="menuitem"], [role="option"], [role="radio"]');
        for (const el of candidates) {
          if (!isVisible(el)) continue;
          const lbl = getLabel(el).toLowerCase();
          if (!lbl || lbl.length > 24) continue;
          if (keywords.some((k) => lbl === k || lbl.includes(k))) {
            el.click();
            await sleep(80);
            res.detail.push('selected effort=' + effort);
            break;
          }
        }
      }
    }

    res.detail = res.detail.join('; ');
    return res;
  };
})();
