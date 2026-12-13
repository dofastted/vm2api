#!/usr/bin/env python3
"""Stand-in for the Node fallback. Answers EVERYTHING with 200 and x-served-by: node-stub,
so any response carrying that header was forwarded by the Rust gateway rather than handled by it."""
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
class H(BaseHTTPRequestHandler):
    protocol_version='HTTP/1.1'
    def _do(self):
        n=int(self.headers.get('content-length') or 0)
        if n: self.rfile.read(n)
        body=b'{"stub":"node"}'
        self.send_response(200)
        self.send_header('x-served-by','node-stub'); self.send_header('content-type','application/json')
        self.send_header('content-length',str(len(body))); self.end_headers()
        if self.command!='HEAD': self.wfile.write(body)
    do_GET=do_POST=do_PUT=do_PATCH=do_DELETE=do_HEAD=do_OPTIONS=_do
    def log_message(self,*a): pass
ThreadingHTTPServer(('127.0.0.1',int(sys.argv[1])),H).serve_forever()
