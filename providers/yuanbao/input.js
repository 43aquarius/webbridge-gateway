// Execution Context: injected alongside hook.js in the page DOM world (compatible with isolated world).
// Responsibilities: DOM focus, popup dismissal, capture-phase Enter fallback, explicit submit,
// attachment readiness detection, and new-chat readiness checks.
// Do NOT place fetch/XMLHttpRequest or native DOM prototype overrides here; keep them in hook.js (MAIN world).
(function () {
  function isVisible(el) {
    return !!(el && el.offsetWidth > 0 && el.offsetHeight > 0);
  }

  function findEditor() {
    const selectors = [
      '.ql-editor[contenteditable="true"]',
      'div[contenteditable="true"]',
      'textarea',
    ];
    for (const sel of selectors) {
      const nodes = document.querySelectorAll(sel);
      for (const el of nodes) {
        if (isVisible(el)) return el;
      }
    }
    return null;
  }

  function getEditorText(editor) {
    if (!editor) return '';
    if (editor.tagName === 'TEXTAREA' || editor.tagName === 'INPUT') {
      return String(editor.value || '').trim();
    }
    return String(editor.innerText || editor.textContent || '').trim();
  }

  function dismissGuidePopups() {
    const candidates = document.querySelectorAll('button, div[role="button"], span[role="button"]');
    for (const el of candidates) {
      if (!isVisible(el)) continue;
      const txt = (el.textContent || '').trim();
      if (txt === '我知道了' || txt === '知道了' || txt === '跳过引导' || txt === '暂不开启') {
        try {
          el.click();
        } catch (_) {}
      }
    }
  }

  function clickSendButton() {
    const direct =
      document.querySelector('#yuanbao-send-btn') ||
      document.querySelector('[class*="SendButton_sendButton"]');
    if (direct && isVisible(direct)) {
      direct.click();
      return true;
    }
    const btns = document.querySelectorAll('button, div[role="button"]');
    for (const el of btns) {
      if (!isVisible(el)) continue;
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
  }

  // Capture-phase Enter fallback on document so Quill (.ql-editor) bubble handlers cannot swallow it.
  function attachEnterFallback() {
    if (window.__wbYuanbaoEnterFallbackAttached) return;
    window.__wbYuanbaoEnterFallbackAttached = true;
    document.addEventListener(
      'keydown',
      (e) => {
        if (e.isComposing || e.key !== 'Enter' || e.shiftKey || e.ctrlKey || e.metaKey || e.altKey) {
          return;
        }
        const editor = findEditor();
        if (!editor) return;
        const active = document.activeElement;
        if (active && active !== editor && !editor.contains(active)) {
          return;
        }
        setTimeout(() => {
          const remaining = getEditorText(findEditor() || editor);
          if (remaining.length > 0) {
            clickSendButton();
          }
        }, 120);
      },
      true
    );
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
    dismissGuidePopups();
    const el = findEditor();
    if (!el) return false;
    el.scrollIntoView({ block: 'center', behavior: 'instant' });
    el.focus();
    attachEnterFallback();
    return true;
  };

  window.__wbClearInput = function () {
    const el = findEditor();
    if (!el) return false;
    if (getEditorText(el).length === 0) return true;
    return clearEditor(el);
  };

  window.__wbSubmitInput = function () {
    return clickSendButton();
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

  function hasUsableFileInput() {
    const inputs = document.querySelectorAll('input[type="file"]');
    for (const inp of inputs) {
      if ((inp.getAttribute('accept') || '').trim().length > 0 && (!inp.files || inp.files.length === 0)) {
        return true;
      }
    }
    return false;
  }

  function clearStaleFileInputs() {
    const inputs = document.querySelectorAll('input[type="file"]');
    for (const inp of inputs) {
      if ((inp.getAttribute('accept') || '').trim().length > 0 && inp.files && inp.files.length > 0) {
        try {
          inp.value = '';
          inp.remove();
        } catch (_) {}
      }
    }
  }

  window.__wbPrepareAttachmentInput = async function () {
    clearStaleFileInputs();
    if (hasUsableFileInput()) {
      return true;
    }
    if (typeof window.__wbEnsureFileInputMounted === 'function') {
      try {
        return Boolean(await window.__wbEnsureFileInputMounted());
      } catch (_) {
        return hasUsableFileInput();
      }
    }
    return hasUsableFileInput();
  };

  window.__wbClickStop = function () {
    const direct =
      document.querySelector('#yuanbao-stop-btn') ||
      document.querySelector('[class*="StopButton"]');
    if (direct && isVisible(direct)) {
      direct.click();
      return true;
    }
    const btns = document.querySelectorAll('button, div[role="button"]');
    for (const el of btns) {
      if (!isVisible(el)) continue;
      const label = (
        el.getAttribute('aria-label') ||
        el.getAttribute('title') ||
        el.textContent ||
        ''
      ).toLowerCase();
      if (label.includes('停止') || label.includes('暂停') || label.includes('stop')) {
        el.click();
        return true;
      }
    }
    return false;
  };

  window.__wbWaitAttachmentReady = function (filename) {
    const bodyText = (document.body && document.body.innerText) || '';
    const hasLoading = /上传中|解析中|读取中|uploading|parsing/i.test(bodyText);
    if (hasLoading) return false;

    const rawName = String(filename || '').trim();
    const stemName = rawName.replace(/\.[^./\\]+$/, '');
    if (rawName && (bodyText.includes(rawName) || (stemName && bodyText.includes(stemName)))) {
      return true;
    }

    const chips = document.querySelectorAll(
      '[class*="FileList_inputFileListItem"], [class*="FileCard"], [class*="Attachment"], [class*="upload-file"], [class*="file-item"]'
    );
    return chips.length > 0;
  };

  window.__wbNewChat = function () {
    const btns = document.querySelectorAll('button, div[role="button"], a');
    for (const el of btns) {
      if (!isVisible(el)) continue;
      const label = (
        el.getAttribute('aria-label') ||
        el.getAttribute('title') ||
        el.textContent ||
        ''
      )
        .trim()
        .toLowerCase();
      if (label === '新建对话' || label === '开启新对话' || label === '新对话' || label === 'new chat') {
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
    return false;
  }

  function matchYuanbaoModel(label, target) {
    const l = String(label || '').toLowerCase();
    const t = String(target || '').toLowerCase();
    if (!l || !t) return false;
    if (l.includes(t)) return true;
    if ((t === 'hunyuan' || t === 'hy' || t === 't1') && (l.includes('混元') || l.includes('hunyuan'))) return true;
    if ((t === 'deepseek' || t === 'ds' || t === 'r1') && l.includes('deepseek')) return true;
    return false;
  }

  window.__wbConfigureModelAndEffort = async function (opts) {
    const res = { ok: true, model_applied: false, effort_applied: false, detail: [] };
    if (!opts || typeof opts !== 'object') return res;

    const getLbl = (el) =>
      (el.getAttribute('aria-label') || el.getAttribute('title') || el.textContent || '')
        .replace(/\s+/g, ' ')
        .trim();

    // 1) Switch model (Hunyuan 混元 / DeepSeek)
    if (opts.model && String(opts.model).trim()) {
      const target = String(opts.model).trim().toLowerCase();
      const btns = document.querySelectorAll('button, div[role="button"], span[role="button"]');
      let trigger = null;
      for (const el of btns) {
        if (!isVisible(el)) continue;
        const lbl = getLbl(el);
        if (!lbl || lbl.length > 32) continue;
        if (/混元|hunyuan|deepseek/i.test(lbl) && !/深度思考/.test(lbl)) {
          trigger = el;
          break;
        }
      }
      if (trigger) {
        const curLbl = getLbl(trigger);
        if (matchYuanbaoModel(curLbl, target)) {
          res.model_applied = true;
          res.current_model = curLbl;
          res.detail.push('model already matched: ' + curLbl);
        } else {
          trigger.click();
          await new Promise((r) => setTimeout(r, 180));
          const items = document.querySelectorAll('[role="menuitem"], [role="option"], li, button, div[role="button"]');
          let matched = null;
          for (const item of items) {
            if (!isVisible(item) || item === trigger) continue;
            const lbl = getLbl(item);
            if (!lbl || lbl.length > 64) continue;
            if (matchYuanbaoModel(lbl, target)) {
              matched = item;
              break;
            }
          }
          if (matched) {
            matched.click();
            await new Promise((r) => setTimeout(r, 120));
            res.model_applied = true;
            res.current_model = getLbl(matched);
            res.detail.push('switched model to ' + res.current_model);
          } else {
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

    // 2) Switch DeepThink (深度思考)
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
        const lbl = getLbl(el).toLowerCase();
        if (!lbl || lbl.length > 28) continue;
        if (lbl.includes('深度思考') || lbl.includes('deep think') || lbl === '思考') {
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
