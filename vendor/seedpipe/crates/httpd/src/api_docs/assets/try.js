// Try it on the API docs page (/api/docs). The page's own behaviour
// (filtering, navigation, the token field) is Datastar attributes; this
// script does only what Datastar cannot: send a form's request to this
// origin and show the raw answer, download the OpenAPI document with the
// token, and copy. The token (kept in this tab's sessionStorage by the page,
// never in a URL or localStorage) goes out only as an Authorization header to
// this origin; cookies are never sent.
'use strict';
(() => {
  // Most of a body read; streams and media are cut off sooner.
  const CAP = 262144;
  const $ = (selector, root = document) => root.querySelector(selector);
  const auth = () => {
    const token = $('#token');
    const value = token ? token.value.trim() : '';
    return value ? { Authorization: 'Bearer ' + value } : {};
  };
  const el = (tag, text, className) => {
    const node = document.createElement(tag);
    if (text !== undefined) node.textContent = text;
    if (className) node.className = className;
    return node;
  };
  const PRE = 'mt-2 max-h-96 overflow-auto rounded-box bg-base-300 p-3 text-xs whitespace-pre-wrap break-all';
  const quote = (text) => "'" + text.replace(/'/g, "'\\''") + "'";
  // A button that copies `text()`; without the Clipboard API (plain HTTP to
  // another device) it selects the text to copy by hand.
  const copier = (label, text, select) => {
    const button = el('button', label, 'btn btn-xs mt-1');
    button.type = 'button';
    button.addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText(text());
        button.textContent = 'Copied';
      } catch {
        getSelection().selectAllChildren(select);
        button.textContent = 'Selected: press Ctrl+C';
      }
      setTimeout(() => (button.textContent = label), 2000);
    });
    return button;
  };

  const download = $('#download');
  if (download) {
    download.addEventListener('click', async () => {
      const status = $('#download-status');
      status.textContent = 'Downloading…';
      try {
        const response = await fetch('/api/v1/openapi.yaml', { headers: auth(), credentials: 'omit', cache: 'no-store' });
        if (!response.ok) {
          status.textContent = `${response.status} ${response.statusText}` + (response.status === 401 ? ': enter the token above' : '');
          return;
        }
        const url = URL.createObjectURL(await response.blob());
        const link = el('a');
        link.href = url;
        link.download = 'seedpipe-openapi.yaml';
        document.body.append(link);
        link.click();
        link.remove();
        setTimeout(() => URL.revokeObjectURL(url), 10000);
        status.textContent = 'Saved as seedpipe-openapi.yaml.';
      } catch (error) {
        status.textContent = 'Failed: ' + error.message;
      }
    });
  }

  document.addEventListener('submit', (event) => {
    const form = event.target.closest('form[data-try]');
    if (!form) return;
    event.preventDefault();
    send(form);
  });

  async function send(form) {
    const method = form.dataset.method;
    const status = $('[role=status]', form);
    const result = $('[data-result]', form);
    const headers = auth();
    const query = new URLSearchParams();
    let path = form.dataset.path;
    for (const input of form.querySelectorAll('[data-in]')) {
      const value = input.value.trim();
      if (!value) continue;
      if (input.dataset.in === 'path') path = path.replace('{' + input.name + '}', encodeURIComponent(value));
      else if (input.dataset.in === 'query') query.append(input.name, value);
      else headers[input.name] = value;
    }
    const missing = path.match(/\{([^}]+)\}/);
    if (missing) {
      status.replaceChildren(el('span', `Fill in ${missing[1]}.`, 'text-error'));
      const field = $(`[data-in="path"][name="${CSS.escape(missing[1])}"]`, form);
      if (field) field.focus();
      return;
    }
    const search = query.toString();
    const url = path + (search ? '?' + search : '');
    const init = { method, headers, credentials: 'omit', cache: 'no-store' };
    const body = $('textarea', form);
    if (body) {
      // JSON endpoints want the type even with an empty body.
      headers['Content-Type'] = 'application/json';
      if (body.value.trim()) {
        try {
          JSON.parse(body.value);
        } catch (error) {
          status.replaceChildren(el('span', 'The body is not valid JSON: ' + error.message, 'text-error'));
          body.focus();
          return;
        }
        init.body = body.value;
      }
    }
    if (method !== 'GET' && method !== 'HEAD' && !confirm(`Send ${method} ${url} to this server? It may change it.`)) {
      status.textContent = 'Not sent.';
      return;
    }
    const button = $('button[type=submit]', form);
    button.disabled = true;
    status.replaceChildren(el('span', undefined, 'loading loading-spinner loading-xs'));
    result.replaceChildren();
    const abort = new AbortController();
    // Past the longest wait for a magnet's metadata (wait_seconds, 120 s).
    let timer = setTimeout(() => abort.abort(), 130000);
    const started = performance.now();
    try {
      const response = await fetch(url, { ...init, signal: abort.signal });
      const took = Math.round(performance.now() - started);
      const type = response.headers.get('content-type') || '';
      // Media, downloads and event streams: headers and size only.
      const shown = /json|yaml|xml|mpegurl|^text\//i.test(type) && !/event-stream/i.test(type);
      let text = '';
      let size = 0;
      let cut = false;
      if (response.body) {
        clearTimeout(timer);
        timer = setTimeout(() => {
          cut = true;
          abort.abort();
        }, shown ? 30000 : 3000);
        const reader = response.body.getReader();
        const decoder = new TextDecoder();
        try {
          for (;;) {
            const { done, value } = await reader.read();
            if (done) break;
            size += value.length;
            if (shown) text += decoder.decode(value, { stream: true });
            if (size >= CAP) {
              cut = true;
              reader.cancel();
              break;
            }
          }
        } catch (error) {
          if (!cut) throw error;
        }
      }
      const badge = response.ok ? 'badge badge-success badge-sm font-mono' : 'badge badge-error badge-sm font-mono';
      const note = cut ? `stopped after ${size} bytes` : `${size} bytes`;
      status.replaceChildren(el('span', `${response.status} ${response.statusText}`.trim(), badge), ` ${took} ms · ${note}`);
      if (response.redirected) result.append(el('p', 'Redirected to ' + response.url, 'mt-2 text-xs'));
      if (shown && text) {
        if (/json/i.test(type) && !cut) {
          try {
            text = JSON.stringify(JSON.parse(text), null, 2);
          } catch {
            // Shown as it came.
          }
        }
        const pre = el('pre', text, PRE);
        result.append(pre, copier('Copy body', () => text, pre));
      } else if (method !== 'HEAD') {
        result.append(el('p', shown ? 'Empty body.' : `Body not shown (${type || 'no type'}).`, 'mt-2 text-xs text-base-content/70'));
      }
      const lines = [];
      response.headers.forEach((value, name) => lines.push(`${name}: ${value}`));
      result.append(fold(`Response headers (${lines.length})`, el('pre', lines.join('\n'), PRE), method === 'HEAD'));
    } catch (error) {
      status.replaceChildren(el('span', error.name === 'AbortError' ? 'Timed out.' : 'Failed: ' + error.message, 'text-error'));
    } finally {
      clearTimeout(timer);
      button.disabled = false;
    }
    let curl = method === 'HEAD' ? 'curl -I' : method === 'GET' ? 'curl' : 'curl -X ' + method;
    for (const [name, value] of Object.entries(headers)) {
      curl += name === 'Authorization' ? ' -H "Authorization: Bearer $TOKEN"' : ' -H ' + quote(`${name}: ${value}`);
    }
    if (init.body) curl += ' --data ' + quote(init.body);
    curl += ' ' + quote(location.origin + url);
    const pre = el('pre', curl, PRE);
    const box = fold('As a curl command', pre, false);
    box.append(copier('Copy curl', () => curl, pre));
    result.append(box);
  }

  // A folded section of the answer.
  function fold(title, content, open) {
    const details = el('details', undefined, 'mt-2');
    details.open = open;
    details.append(el('summary', title, 'cursor-pointer text-xs text-base-content/70'), content);
    return details;
  }
})();
