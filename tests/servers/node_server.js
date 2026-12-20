const http = require("http");
const version = process.argv[2];
const port = Number(process.argv[3] || 8000);
const server = http.createServer((req, res) => {
  if (req.url.startsWith("/slow")) {
    const secs = Number(req.url.split("=")[1] || 3);
    res.writeHead(200, { "Content-Type": "text/plain" });
    res.write(`${version} slow start\n`);
    const t = setInterval(() => res.write("."), 100);
    setTimeout(() => {
      clearInterval(t);
      res.end(`\n${version} slow done\n`);
    }, secs * 1000);
    return;
  }
  const body = `${version}\n`;
  res.writeHead(200, { "Content-Type": "text/plain", "Content-Length": Buffer.byteLength(body) });
  res.end(body);
});
server.listen(port, () => {
  console.log(`${version} pid ${process.pid} serving on port ${port}`);
});
