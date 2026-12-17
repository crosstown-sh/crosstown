// The site is static files. This Worker sends plain HTTP and www to
// https://crosstown.sh, serves the install script as plain text at /install
// and /install.sh, and adds security headers to every response.
const home = 'crosstown.sh';
// Both addresses serve dist/install.sh, a copy of site/install.sh.
const installer = new Set(['/install', '/install.sh']);

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.protocol === 'http:' || url.hostname === 'www.' + home) {
      url.protocol = 'https:';
      url.hostname = home;
      url.port = '';
      return Response.redirect(url.toString(), 301);
    }
    const script = installer.has(url.pathname);
    const response = await env.ASSETS.fetch(script ? new Request(new URL('/install.sh', url), request) : request);
    const headers = new Headers(response.headers);
    if (script && response.ok) {
      // Read in a browser or piped to sh, never cached past a new release.
      headers.set('Content-Type', 'text/plain; charset=utf-8');
      headers.set('Cache-Control', 'no-cache');
    }
    headers.set('Strict-Transport-Security', 'max-age=31536000; includeSubDomains');
    headers.set('X-Content-Type-Options', 'nosniff');
    headers.set('Referrer-Policy', 'strict-origin-when-cross-origin');
    return new Response(response.body, {status: response.status, statusText: response.statusText, headers});
  },
};
