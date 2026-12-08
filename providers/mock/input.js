window.__wbFocusInput = function () {
  const ta = document.getElementById('chat-input');
  if (!ta) return false;
  ta.focus();
  return true;
};

window.__wbClickStop = function () {
  const btn = document.getElementById('stop-btn');
  if (btn && btn.offsetParent !== null) {
    btn.click();
    return true;
  }
  return false;
};
