import { expect, test } from '@playwright/test';

for (const [entry, button] of [['/accounts', 'Connect account'], ['/connections', 'Add connection']]) {
test(`${button} saves an API key as a private account with a live connection`, async ({ page }, testInfo) => {
  const secret = 'e2e-private-anthropic-key';
  await page.goto(entry);
  await page.getByRole('button', { name: button, exact: true }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByLabel('Provider', { exact: true }).click();
  await page.getByRole('option', { name: 'Anthropic', exact: true }).click();
  await expect(dialog.getByLabel('API key', { exact: false })).toHaveAttribute('type', 'password');
  await dialog.getByLabel('API key', { exact: false }).fill(secret);
  await dialog.getByLabel('Account name').fill('API account e2e');
  await expect(dialog.getByLabel('Models (comma-separated patterns)')).toHaveValue('claude-*');
  await dialog.getByRole('button', { name: 'Save', exact: true }).click();
  await expect(dialog).toBeHidden();
  await page.goto('/accounts');
  await expect(page.getByRole('heading', { name: 'API account e2e', exact: true })).toBeVisible();
  await page.screenshot({ path: testInfo.outputPath('api-account.png'), fullPage: true });
  const response = await page.request.get('/admin/v1/accounts');
  const text = await response.text();
  expect(text).not.toContain(secret);
  const account = JSON.parse(text).items.find((a: { label: string }) => a.label === 'API account e2e');
  expect(account.provider).toBe('anthropic');
  expect(account.status).toBe('active');
  expect(account.has_refresh_token).toBe(false);
  expect(account.expires_at).toBeNull();
  const connections = (await (await page.request.get('/admin/v1/connections')).json()).items;
  expect(connections.some((c: { id: string }) => c.id === account.id)).toBe(true);
  expect((await page.request.delete(`/admin/v1/accounts/${account.id}`)).ok()).toBe(true);
  await page.reload();
  await expect(page.getByRole('heading', { name: 'API account e2e', exact: true })).toHaveCount(0);
});
}
