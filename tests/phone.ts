import assert from "node:assert/strict"

const sdk = process.argv[2]
const { parseOffer, pairingToken, phoneToken, grantToken } = await import(
  sdk + "/../mobile/modules/miniapp/src/link/index.ts"
)
const { dialTunnel } = await import(sdk + "/miniapp-cli/src/iroh-tunnel.ts")
const offer = parseOffer(await Bun.stdin.text())
const tunnel = await dialTunnel({ ticket: offer.ticket, token: "" })
const base = "http://127.0.0.1:" + tunnel.ports[0]
const service = "http://127.0.0.1:" + tunnel.ports[1]
async function call(path: string, token: string, body?: object) {
  const res = await fetch(base + path, {
    headers: { authorization: "Bearer " + token },
    method: body ? "POST" : "GET",
    body: body ? JSON.stringify(body) : undefined,
  })
  assert.equal(res.status, 200)
  return res.json()
}
try {
  const paired = await call("/pair", pairingToken(offer.secret), {phoneName: "Test device"})
  const phone = phoneToken(paired.phoneId, paired.phoneSecret)
  const models = await call("/ai/models", phone)
  assert.deepEqual(models.models, ["tiny"])
  assert.equal((await fetch(service + "/")).status, 401)
  const app = await call("/grants", phone, { app: "com.tetramo.test", service: "notes" })
  const token = grantToken(paired.phoneId, app.grantId, app.grantSecret)
  const response = await fetch(service + "/?link=" + encodeURIComponent(token))
  assert.equal(await response.text(), "remote")
  const ws = new WebSocket(service.replace("http:", "ws:") + "/socket?link=" + encodeURIComponent(token))
  try {
    const message = await new Promise((resolve, reject) => {
      ws.onmessage = event => resolve(event.data)
      ws.onerror = () => reject(new Error("WebSocket failed"))
    })
    assert.equal(message, "remote")
  } finally {
    ws.close()
  }
} finally {
  await tunnel.close()
}
