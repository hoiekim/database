// The TypeScript client's side of bench/clients/across.py: the client is
// the package built at process.argv[2].
const [dir, port, runs, warm, shape] = process.argv.slice(2);
const { Client, Update, col } = await import(`${dir}/dist/src/index.js`);
const db = await Client.connect(`database://bank:secret@127.0.0.1:${port}`);
const ids = shape === "two" ? [1, 2] : [1];
const one = () =>
  db.transaction(async (tx) => {
    for (const id of ids) await tx.get("accounts", [id]);
    for (const id of ids) await tx.update(Update.table("accounts").key([id]).set("balance", col("balance").add(1)));
  });
for (let i = 0; i < Number(warm); i++) await one();
const times = [];
for (let i = 0; i < Number(runs); i++) {
  const start = process.hrtime.bigint();
  await one();
  times.push(Number(process.hrtime.bigint() - start) / 1000);
}
db.close();
times.sort((a, b) => a - b);
console.log(`${times[Math.floor(times.length / 2)].toFixed(1)} ${times[Math.floor(times.length * 0.99)].toFixed(1)}`);
