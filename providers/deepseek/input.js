window.__wbFocusInput = function () {
  const selectors = ['textarea', 'div[contenteditable="true"]', '[role="textbox"]'];
  for (const sel of selectors) {
    const el = document.querySelector(sel);
    if (el && el.offsetWidth > 0 && el.offsetHeight > 0) {
      el.focus();
      return true;
    }
  }
  return false;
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
