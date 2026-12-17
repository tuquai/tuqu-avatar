// node --test tests/web/obs-ws.test.mjs
import test from 'node:test';
import assert from 'node:assert/strict';
import { createHash, randomBytes } from 'node:crypto';
import { sha256, authResponse } from '../../web/obs-ws.mjs';

const nodeSha = (buf) => createHash('sha256').update(buf).digest();

test('sha256 matches node for empty, block-edge and long inputs', () => {
  for (const len of [0, 1, 55, 56, 63, 64, 65, 119, 1000]) {
    const bytes = randomBytes(len);
    assert.deepEqual(Buffer.from(sha256(new Uint8Array(bytes))), nodeSha(bytes), `length ${len}`);
  }
});

test('the OBS auth answer follows the obs-websocket 5 recipe, including non-ASCII passwords', () => {
  const password = '密码 supersecretpassword', salt = 'lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI=';
  const challenge = '+IxH4CnCiqpX1rM9scsNynZzbOe4KhDeYcTNS3PDaeY=';
  const secret = nodeSha(Buffer.from(password + salt)).toString('base64');
  const expected = nodeSha(Buffer.from(secret + challenge)).toString('base64');
  assert.equal(authResponse(password, salt, challenge), expected);
});
