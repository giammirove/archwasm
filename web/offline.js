// For opening the page from disk without a server (see scripts/build-site.mjs). Browsers then
// refuse to fetch files or start workers from them. Scripts may still be loaded by tag, so the
// data comes as scripts that call `file`, and the worker is started from a string.
{
  const wanted = new Map();
  const decode = Uint8Array.fromBase64?.bind(Uint8Array) ?? ((s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0)));
  window.file = (name, data) => { wanted.get(name)?.(decode(data)); };
  window.offline = {
    worker() {
      const worker = new Worker(URL.createObjectURL(new Blob(['WORKER'], { type: 'text/javascript' })));
      worker.addEventListener('message', ({ data: { need } }) => {
        if (!need) return;
        const script = document.createElement('script');
        const finish = (bytes) => {
          wanted.delete(need);
          script.remove();
          worker.postMessage({ file: need, bytes }, bytes ? [bytes.buffer] : []);
        };
        wanted.set(need, finish);
        script.src = `files/${need}.js`;
        script.onerror = () => finish(null);
        document.head.append(script);
      });
      return worker;
    },
  };
}
