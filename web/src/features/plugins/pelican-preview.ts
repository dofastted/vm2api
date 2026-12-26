const STATIC_CSP_META =
  "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; script-src 'none'; img-src data:; font-src data:; connect-src 'none'; base-uri 'none'; form-action 'none'\">"

const OFFLINE_SCRIPT_CSP_META =
  "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; media-src 'none'; object-src 'none'; frame-src 'none'; child-src 'none'; worker-src 'none'; base-uri 'none'; form-action 'none'\">"

const FIT_STYLE =
  '<style data-vm2-fit>html,body{margin:0!important;padding:0!important;width:100%!important;height:100%!important;overflow:hidden!important;background:#f5f2e9}body{display:grid!important;grid-template:minmax(0,1fr)/minmax(0,1fr)!important;place-items:center!important}body>div:only-child,body>main:only-child{max-width:100%!important;max-height:100%!important;min-height:0!important;min-width:0!important}svg{max-width:100%!important;max-height:100vh!important;width:100%!important;height:100%!important;object-fit:contain!important}</style>'

export function buildSafePelicanPreviewDoc(
  rawHtml: string,
  allowScripts: boolean,
  compactFit = false
): string {
  // Always strip external <script src=...> tags. Inline scripts run only inside
  // an opaque-origin sandbox="allow-scripts" (never allow-same-origin) + offline CSP.
  let html = rawHtml.replace(/<script\b[^>]*\bsrc\s*=[\s\S]*?<\/script>/gi, '')
  html = html.replace(/<script\b[^>]*\bsrc\s*=[^>]*\/?>/gi, '')
  if (!allowScripts) {
    html = html
      .replace(/<script\b[\s\S]*?<\/script>/gi, '')
      .replace(/<script\b[^>]*\/?>/gi, '')
      .replace(/\son[a-z]+\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+)/gi, '')
  }
  const csp = allowScripts ? OFFLINE_SCRIPT_CSP_META : STATIC_CSP_META
  const wrapperStyle =
    '<style>html,body{margin:0;padding:0;width:100%;height:100%;min-height:100vh;background:#f5f2e9}body{display:grid;place-items:center}svg{width:100%;height:auto;max-width:100%;max-height:100vh;object-fit:contain}</style>'
  const style = compactFit
    ? FIT_STYLE
    : /<html[\s>]/i.test(html)
      ? ''
      : wrapperStyle
  // The policy must precede every byte of model output: a meta CSP does not
  // cover scripts parsed before it.
  return `<!DOCTYPE html>${csp}${style}${html}`
}
