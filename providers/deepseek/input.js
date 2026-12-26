// Execution Context: injected alongside hook.js in the page DOM world (compatible with isolated world).
// Responsibilities: DOM focus, explicit submit fallback, attachment readiness, and new-chat readiness checks.
// Do NOT place fetch/XMLHttpRequest or native DOM prototype overrides here; keep them in hook.js (MAIN world).
(function () {
  function isVisible(el) {
    return !!(el && el.offsetWidth > 0 && el.offsetHeight > 0);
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

  function findEditor() {
    const selectors = ['textarea', 'div[contenteditable="true"]', '[role="textbox"]'];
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

  window.__wbFocusInput = function () {
    if (typeof window.__wbEnsureDeepseekHook === 'function') window.__wbEnsureDeepseekHook();
    const el = findEditor();
    if (!el) return false;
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
    if (typeof window.__wbEnsureDeepseekHook === 'function') window.__wbEnsureDeepseekHook();
    const btns = document.querySelectorAll('div[role="button"], button');
    for (const el of btns) {
      if (!isButtonEnabled(el)) continue;
      const label = (
        el.getAttribute('aria-label') ||
        el.getAttribute('title') ||
        el.textContent ||
        ''
      )
        .trim()
        .toLowerCase();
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
    const btns = document.querySelectorAll('div[role="button"], button');
    for (const el of btns) {
      if (el.offsetParent === null) continue;
      const label = (el.getAttribute('aria-label') || el.textContent || '').toLowerCase();
      if (label.includes('stop') || label.includes('停止')) {
        el.click();
        return true;
      }
    }
    return false;
  };

  window.__wbWaitAttachmentReady = function (filename) {
    const bodyText = (document.body && document.body.innerText) || '';
    const hasUploading = /上传中|解析中|uploading|parsing/i.test(bodyText);
    if (hasUploading) return false;
    const rawName = String(filename || '').trim();
    const stemName = rawName.replace(/\.[^./\\]+$/, '');
    if (rawName && (bodyText.includes(rawName) || (stemName && bodyText.includes(stemName)))) {
      return true;
    }
    const chips = document.querySelectorAll('[class*="file"], [class*="attachment"], [class*="upload"]');
    return chips.length > 0;
  };

  window.__wbNewChat = function () {
    const btns = document.querySelectorAll('div[role="button"], button, a');
    for (const el of btns) {
      if (el.offsetParent === null) continue;
      const label = (el.getAttribute('aria-label') || el.textContent || '').trim().toLowerCase();
      if (label === '开启新对话' || label === '新对话' || label === 'new chat') {
        el.click();
        return true;
      }
    }
    return false;
  };

  function isToggleActive(el) {
    if (!el) return false;
    if (el.getAttribute('aria-pressed') === 'true' || el.getAttribute('aria-checked') === 'true') return true;
    const dsState = String(el.getAttribute('data-state') || '').toLowerCase();
    if (dsState === 'on' || dsState === 'checked' || dsState === 'active') return true;
    if (el.getAttribute('data-selected') === 'true' || el.getAttribute('data-active') === 'true') return true;
    const cls = String(el.className || '').toLowerCase();
    if (/(?:^|[\s_-])(active|selected|checked|is-active|enabled)(?:$|[\s_-])/.test(cls)) return true;
    try {
      const style = window.getComputedStyle(el);
      const bg = String(style.backgroundColor || '').toLowerCase();
      // DeepSeek highlights DeepThink pill with a blue tint when active
      const m = /rgba?\((\d+),\s*(\d+),\s*(\d+)/.exec(bg);
      if (m && Number(m[3]) > Number(m[1]) + 20 && Number(m[3]) > 150) return true;
    } catch (_) {}
    return false;
  }

  window.__wbConfigureModelAndEffort = async function (opts) {
    const res = { ok: true, model_applied: false, effort_applied: false, detail: [] };
    if (!opts || typeof opts !== 'object') return res;

    const modelStr = opts.model ? String(opts.model).trim().toLowerCase() : '';
    const effort = opts.effort ? String(opts.effort).trim().toLowerCase() : '';
    let wantThinking =
      typeof opts.thinking === 'boolean'
        ? opts.thinking
        : effort
        ? effort !== 'none' && effort !== 'off'
        : null;

    if (wantThinking === null && modelStr) {
      if (modelStr.includes('r1') || modelStr.includes('reasoner') || modelStr.includes('think')) {
        wantThinking = true;
      } else if (modelStr.includes('v3') || modelStr.includes('chat')) {
        wantThinking = false;
      }
    }

    if (wantThinking !== null) {
      const btns = document.querySelectorAll('div[role="button"], button, span[role="button"]');
      let thinkBtn = null;
      for (const el of btns) {
        if (!isVisible(el)) continue;
        const lbl = (el.getAttribute('aria-label') || el.getAttribute('title') || el.textContent || '')
          .replace(/\s+/g, ' ')
          .trim()
          .toLowerCase();
        if (!lbl || lbl.length > 28) continue;
        if (lbl.includes('深度思考') || lbl.includes('deepthink') || lbl === 'r1') {
          thinkBtn = el;
          break;
        }
      }
      if (thinkBtn) {
        const active = isToggleActive(thinkBtn);
        if (active !== wantThinking) {
          thinkBtn.click();
          await new Promise((r) => setTimeout(r, 120));
        }
        res.effort_applied = true;
        res.model_applied = Boolean(modelStr);
        res.thinking_enabled = wantThinking;
        res.detail.push('deepthink=' + wantThinking);
      } else {
        res.detail.push('deepthink toggle not found');
      }
    }

    res.detail = res.detail.join('; ');
    return res;
  };
})();
