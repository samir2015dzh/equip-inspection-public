#!/usr/bin/env node
// 采集端填表页页面脚本的浏览器级检查：数值项自动判定（工单 #79②）、提交前预检（工单 #71①）、
// 刷新后取回修改凭证（工单 #79③）——手动运行，不进 CI。
//
// 为什么要它：数值项填值后由页面脚本自动选「正常/异常」、点提交时页面先查缺项，这些逻辑只在浏览器里跑，
// cargo test 的流程测试（只发 HTTP 请求）测不到。本脚本用无头 Chromium 按操作者的手法走一遍，把下面几组步骤固定下来：
//   甲组  手选的「异常」不被冲掉：填范围内的值（自动选「正常」）→ 手点「异常」、写故障说明 → 再改数值，结论仍是「异常」；
//         刷新（草稿恢复）后再改数值也一样。
//   乙组  自动判的「异常」改单时甩得掉：首版把值错填到超限（自动判异常）并提交 → 原手机打开改单页，把值改回范围内，
//         结论跟着回到「正常」；刷新（草稿恢复）后再改到超限，结论又跟着变「异常」；最后按修改提交成第 2 版。
//   丙组  手选「正常」后把值改到超限：结论不自动改，但超限飘红当场写明「提交后将自动判为异常」，刷新后提示还在。
//   丁组  写了异常说明、点了故障快捷标签也算操作者亲手表态：之后把值改回范围内，结论仍是「异常」。
//   戊组  提交前预检（工单 #71①）：空表点提交——一个提交请求都不发，缺的各处（铭牌照、没选的项、签名）标出来、汇总列全、
//         滚到第一处；逐处补上标记当场消掉；签名只敲空白仍算没签；补全后只发一次请求并拿到收据。
//         原手机再打开改单页、不勾「确认按修改处理」点提交——同样不发，标出勾选框（改单页不要求铭牌照）；勾上后提交成第 2 版。
//         关掉脚本的浏览器：空表照常发给服务端，由服务端退回并说明（无脚本路径不变、服务端校验原样保留）。
//
//   己组  刷新后取回修改凭证（工单 #79③）：提交已被服务器收妥、但响应（连同修改凭证）丢了——页面显示「网络中断」；
//         操作者一刷新，落到补充上报页，页面脚本凭本机草稿里的提交编号自动换回凭证（POST，编号不进地址），
//         转到那次提交的收据页并提示「已找回你这台手机的修改权」；收据页只清这一班的填表草稿与过期班次的草稿，
//         还能填的班次的草稿留着。再走一遍「发出去之后又改过内容」的情形：换回凭证后转到改单页、草稿恢复，
//         照 #62① 的口径由操作者点「按修改提交」存成新版本。别的手机（没有那个编号）刷新只停在补充上报页。
//
// 怎么跑：
//   1. 一条命令（推荐）：仓库根目录下
//        cargo test -p ei-collector --test ticket79_browser -- --ignored --nocapture
//      它用测试夹具的虚构设备在本机临时端口起一个采集端，再调本脚本，跑完自己收场。
//   2. 对着一个已经在跑的采集端：
//        node scripts/check_fill_page_browser.js <采集端地址> <二维码令牌一> <二维码令牌二> <二维码令牌三> <二维码令牌四>
//      例：node scripts/check_fill_page_browser.js http://127.0.0.1:5001 tok-a tok-b tok-c tok-d
//      四台设备都要绑了带数值项（正常范围上下限都有）的模板，且当前班次还没人提交过；
//      令牌一只打开不提交；令牌二、三、四各会真的提交两到三版本班点检记录——只许对测试环境跑，不要对着正式采集端跑。
//      令牌四那台要连交三版：采集端默认同一来源同一台设备 10 分钟内收下 2 条后再交要先过滑块，
//      跑之前把那个采集端的 COLLECTOR_SLIDER_IP_TOKEN_SUBMITS 调到 3 以上（方式 1 的测试夹具已经调好）。
//
// 前提：本机有 Node 与 Playwright（连同它的 Chromium）。仓库没有前端依赖清单，Playwright 不随仓库安装，要在跑检查的机器上自备。
//
// 预期输出：每一步一行「✔ 步骤：页面实际状态」，末尾「全部通过（N 项）」，退出码 0；
//           任何一步不符打「✘ …… 期望 ……」，末尾「有 K 项不符」，退出码 1。

const { chromium } = require('playwright');

const [baseUrl, tokenOpenOnly, tokenSubmit, tokenPrecheck, tokenRecover] = process.argv.slice(2);
if (!baseUrl || !tokenOpenOnly || !tokenSubmit || !tokenPrecheck || !tokenRecover) {
  console.error('用法：node scripts/check_fill_page_browser.js <采集端地址> <二维码令牌一> <二维码令牌二> <二维码令牌三> <二维码令牌四>');
  process.exit(2);
}

// 1×1 像素的 JPEG，充当铭牌照（采集端只管收下，照片校验在主系统事后做）
const TINY_JPEG = Buffer.from(
  '/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAAMCAgICAgMCAgIDAwMDBAYEBAQEBAgGBgUGCQgKCgkICQkKDA8MCgsOCwkJDRENDg8QEBEQCgwSExIQEw8QEBD/yQALCAABAAEBAREA/8wABgAQEAX/2gAIAQEAAD8A0s8g/9k=',
  'base64',
);

let passed = 0;
let failed = 0;

/** 比对页面状态里的若干项；不符的记一笔，脚本继续往下走，把所有不符一次列全。 */
function expectState(step, actual, expected) {
  const wrong = Object.keys(expected).filter((key) => {
    const want = expected[key];
    return want instanceof RegExp ? !want.test(String(actual[key])) : actual[key] !== want;
  });
  if (wrong.length === 0) {
    passed += 1;
    console.log(`  ✔ ${step}：${JSON.stringify(actual)}`);
    return;
  }
  failed += 1;
  const wanted = wrong.map((key) => `${key} 应为 ${expected[key] instanceof RegExp ? expected[key] : JSON.stringify(expected[key])}`).join('，');
  console.log(`  ✘ ${step}：${JSON.stringify(actual)}　期望 ${wanted}`);
}

/** 打开填表页：每班最后一小时会先出「确认给下一班填写」，选「填当前班」；第一次用的 3 步引导卡点「跳过」。 */
async function openFillPage(page, token) {
  await page.goto(`${baseUrl}/f/${token}`);
  const stayCurrent = page.locator('a', { hasText: '不是，我填当前班' });
  if (await stayCurrent.count()) {
    await stayCurrent.click();
    await page.waitForLoadState();
  }
  await dismissGuide(page);
  if (!(await page.locator('#fill-form').count())) {
    const text = (await page.textContent('body')).replace(/\s+/g, ' ').slice(0, 160);
    throw new Error(`令牌 ${token} 打开的不是填表页（设备没绑模板、或当前班次已有人提交？）：${text}`);
  }
}

async function dismissGuide(page) {
  const skip = page.locator('#first-guide-skip');
  if (await skip.isVisible().catch(() => false)) await skip.click();
}

/** 刷新页面（草稿恢复），停在同一个班次上。 */
async function reloadPage(page) {
  await page.reload();
  await dismissGuide(page);
}

/** 找页面上第一个上下限都有的数值项，按它的范围算出两个范围内的值和一个超限的值。 */
async function findNumericItem(page) {
  const box = page.locator('input[data-range-check][data-low][data-high]').first();
  if (!(await box.count())) throw new Error('页面上没有上下限都有的数值项，这台设备的模板不适合跑本检查');
  const info = await box.evaluate((n) => ({ name: n.name, low: Number(n.dataset.low), high: Number(n.dataset.high), range: n.dataset.rangeText }));
  const tidy = (v) => String(Number(v.toFixed(4)));
  return {
    id: info.name.replace('value_', ''),
    range: info.range,
    inRange: tidy((info.low + info.high) / 2),
    inRangeOther: tidy(info.low * 0.25 + info.high * 0.75),
    outOfRange: tidy(info.high + (info.high - info.low)),
  };
}

/** 读这个数值项现在的页面状态。 */
function readState(page, id) {
  return page.evaluate((itemId) => {
    const one = (selector) => document.querySelector(selector);
    const picked = one(`input[name=status_${itemId}]:checked`);
    const mark = one(`input[name=auto_judged_${itemId}]`);
    const note = one(`input[name=note_${itemId}]`);
    const alert = one(`#item-${itemId} .range-alert`);
    return {
      结论: picked ? picked.value : '',
      实测值: one(`input[name=value_${itemId}]`).value,
      自动标记: mark ? mark.value : '（页面没有这个字段）',
      说明: note ? note.value : '',
      超限提示: alert && !alert.hidden ? alert.textContent : '',
    };
  }, id);
}

/** 像操作者那样填实测值：键入后离开输入框（超限时页面会弹「请核对小数点」确认框，脚本一律点确定）。 */
async function typeValue(page, id, value) {
  const box = page.locator(`input[name=value_${id}]`);
  await box.fill(value);
  await box.blur();
}

/** 像操作者那样点「正常」或「异常」按钮。 */
async function tapStatus(page, id, status) {
  await page.locator(`#item-${id} .seg label.${status === 'normal' ? 'ok-btn' : 'ab'}`).click();
}

async function newPhone(browser, options = {}) {
  const context = await browser.newContext({ viewport: { width: 390, height: 844 }, ...options });
  const page = await context.newPage();
  page.on('dialog', (dialog) => dialog.accept());
  return { context, page };
}

/** 数这部手机发出去的点检提交请求（POST /f/<令牌>/submit）。 */
function countSubmitRequests(page) {
  const counter = { sent: 0 };
  page.on('request', (request) => {
    if (request.method() === 'POST' && /\/submit$/.test(new URL(request.url()).pathname)) counter.sent += 1;
  });
  return counter;
}

/** 等这么久还没有请求发出去，就算「这次没发」（页面的提交处理是同步的，点击返回时预检已经做完，这只是留个余量）。 */
const NOT_SENT_WAIT_MS = 300;

/** 点提交按钮，稍等，读提交前预检在页面上留下的样子。 */
async function tapSubmitAndReadPrecheck(page, counter) {
  await page.locator('#fill-form button[type=submit]').click();
  await page.waitForTimeout(NOT_SENT_WAIT_MS);
  return readPrecheck(page, counter);
}

/** 读提交前预检的页面状态：发了几次提交请求、汇总写了什么、哪几处被标出来、第一处是不是滚进了屏幕、光标落在哪。 */
async function readPrecheck(page, counter) {
  const state = await page.evaluate(() => {
    const summary = document.getElementById('precheck-summary');
    const shown = summary && !summary.hidden;
    const tips = [...document.querySelectorAll('.precheck-tip')];
    const first = tips[0] && tips[0].getBoundingClientRect();
    return {
      汇总: shown ? summary.querySelector('b').textContent : '',
      标出: tips.map((tip) => tip.textContent.replace(/^⚠ /, '')),
      描红框数: document.querySelectorAll('.precheck-missing').length,
      第一处在屏幕内: first ? first.top >= 0 && first.bottom <= window.innerHeight : null,
      光标: document.activeElement && document.activeElement.name ? document.activeElement.name : '',
      进度框: !document.getElementById('upload-box').hidden,
    };
  });
  return { 已发提交请求: counter.sent, ...state };
}

/** 甲组：手选的「异常」不被冲掉。 */
async function groupHandPickedAbnormalStays(browser) {
  console.log('甲组　手选的「异常」不被自动判定冲掉');
  const { context, page } = await newPhone(browser);
  await openFillPage(page, tokenOpenOnly);
  const item = await findNumericItem(page);
  console.log(`  数值项 ${item.id}，正常范围 ${item.range}`);
  await typeValue(page, item.id, item.inRange);
  expectState(`填范围内的值 ${item.inRange}，系统自动选「正常」`, await readState(page, item.id), { 结论: 'normal', 自动标记: '1' });
  await tapStatus(page, item.id, 'abnormal');
  await page.locator(`input[name=note_${item.id}]`).fill('表针抖动，实际有问题');
  expectState('操作者手点「异常」并写故障说明', await readState(page, item.id), { 结论: 'abnormal', 自动标记: '' });
  await typeValue(page, item.id, item.inRangeOther);
  expectState(`把值改成仍在范围内的 ${item.inRangeOther}，结论仍是「异常」`, await readState(page, item.id), { 结论: 'abnormal', 说明: '表针抖动，实际有问题', 自动标记: '' });
  await reloadPage(page);
  expectState('刷新后草稿恢复，仍是操作者选的「异常」', await readState(page, item.id), { 结论: 'abnormal', 实测值: item.inRangeOther, 自动标记: '' });
  await typeValue(page, item.id, item.inRange);
  expectState(`刷新后再把值改成 ${item.inRange}，结论仍是「异常」`, await readState(page, item.id), { 结论: 'abnormal' });
  await context.close();
}

/** 乙组：自动判的「异常」改单时跟着数值回到「正常」。 */
async function groupAutoAbnormalFollowsValue(browser) {
  console.log('乙组　自动判的「异常」改单时跟着数值回到「正常」');
  const { context, page } = await newPhone(browser);
  await openFillPage(page, tokenSubmit);
  const item = await findNumericItem(page);
  await typeValue(page, item.id, item.outOfRange);
  expectState(`首版把值错填成超限的 ${item.outOfRange}，系统自动选「异常」并飘红`, await readState(page, item.id), { 结论: 'abnormal', 自动标记: '1', 超限提示: /提交后将自动判为异常/ });
  // 其余项逐项点「正常」，拍铭牌、签名、提交
  const otherIds = await page.locator('[data-item]').evaluateAll((nodes, numericId) => nodes.map((n) => n.id.replace('item-', '')).filter((id) => id !== numericId), item.id);
  for (const id of otherIds) await tapStatus(page, id, 'normal');
  await page.setInputFiles('input[name=plate_file]', { name: 'plate.jpg', mimeType: 'image/jpeg', buffer: TINY_JPEG });
  await page.locator('#signer').fill('测试员甲');
  await page.locator('#fill-form button[type=submit]').click();
  await page.waitForURL(/\/r\//);
  console.log(`  首版已提交，收据页：${new URL(page.url()).pathname.replace(/[^/]+$/, '…')}`);
  // 原手机（带着修改凭证）再打开：改单页预填上一版
  await openFillPage(page, tokenSubmit);
  const editable = (await page.locator('input[name=confirm_modify]').count()) > 0;
  expectState('原手机打开改单页，预填上一版并带回「系统自动判的」标记', { 改单表: editable, ...(await readState(page, item.id)) }, { 改单表: true, 结论: 'abnormal', 实测值: item.outOfRange, 自动标记: '1' });
  await typeValue(page, item.id, item.inRange);
  expectState(`把笔误改回范围内的 ${item.inRange}，结论跟着回到「正常」`, await readState(page, item.id), { 结论: 'normal', 自动标记: '1', 超限提示: '' });
  await reloadPage(page);
  expectState('刷新后草稿恢复，标记还在', await readState(page, item.id), { 结论: 'normal', 实测值: item.inRange, 自动标记: '1' });
  await typeValue(page, item.id, item.outOfRange);
  expectState(`刷新后再改到超限的 ${item.outOfRange}，结论跟着变「异常」`, await readState(page, item.id), { 结论: 'abnormal', 自动标记: '1' });
  // 最后把值改回范围内，按修改提交成第 2 版（异常改回正常须填原因）
  await typeValue(page, item.id, item.inRange);
  await page.locator('input[name=confirm_modify]').check();
  await page.locator('input[name=edit_reason]').fill('首版实测值小数点填错');
  await page.locator('#fill-form button[type=submit]').click();
  await page.waitForURL(/\/r\//);
  const receipt = (await page.textContent('body')).replace(/\s+/g, ' ');
  expectState('按修改提交，收据是第 2 版', { 提交成功: receipt.includes('提交成功'), 第2版: receipt.includes('第 2 版') }, { 提交成功: true, 第2版: true });
  await context.close();
}

/** 丙组：手选「正常」后把值改到超限，结论不自动改，但当场看得见会被判异常。 */
async function groupHandPickedNormalSeesAlert(browser) {
  console.log('丙组　手选「正常」后把值改到超限：结论不自动改，超限提示当场可见');
  const { context, page } = await newPhone(browser);
  await openFillPage(page, tokenOpenOnly);
  const item = await findNumericItem(page);
  await typeValue(page, item.id, item.inRange);
  await tapStatus(page, item.id, 'normal');
  expectState('填范围内的值后，操作者自己再点一下已选中的「正常」', await readState(page, item.id), { 结论: 'normal', 自动标记: '' });
  await typeValue(page, item.id, item.outOfRange);
  expectState(`把值改到超限的 ${item.outOfRange}：结论仍是操作者选的「正常」，飘红写明会被判异常`, await readState(page, item.id), { 结论: 'normal', 自动标记: '', 超限提示: /提交后将自动判为异常/ });
  await reloadPage(page);
  expectState('刷新后草稿恢复，超限提示还在', await readState(page, item.id), { 结论: 'normal', 实测值: item.outOfRange, 超限提示: /提交后将自动判为异常/ });
  await context.close();
}

/** 丁组：写异常说明、点故障快捷标签也算操作者亲手表态。 */
async function groupNoteAndTagCountAsOperator(browser) {
  console.log('丁组　写异常说明、点故障快捷标签也算操作者亲手表态');
  let { context, page } = await newPhone(browser);
  await openFillPage(page, tokenOpenOnly);
  const item = await findNumericItem(page);
  await typeValue(page, item.id, item.outOfRange);
  await page.locator(`input[name=note_${item.id}]`).fill('压力表指针卡滞');
  expectState('超限被自动判异常后，操作者写了异常说明', await readState(page, item.id), { 结论: 'abnormal', 自动标记: '' });
  await typeValue(page, item.id, item.inRange);
  expectState(`再把值改回范围内的 ${item.inRange}，结论仍是「异常」、说明还在`, await readState(page, item.id), { 结论: 'abnormal', 说明: '压力表指针卡滞' });
  await context.close();

  ({ context, page } = await newPhone(browser));
  await openFillPage(page, tokenOpenOnly);
  await typeValue(page, item.id, item.outOfRange);
  const tag = page.locator(`#item-${item.id} [data-tags] button`).first();
  if (!(await tag.count())) {
    console.log('  （这台设备所在事业部没有配故障快捷标签，快捷标签一步跳过）');
    await context.close();
    return;
  }
  const tagText = (await tag.textContent()).trim();
  await tag.click();
  expectState(`超限被自动判异常后，操作者点了快捷标签「${tagText}」`, await readState(page, item.id), { 结论: 'abnormal', 说明: tagText, 自动标记: '' });
  await typeValue(page, item.id, item.inRange);
  expectState(`再把值改回范围内的 ${item.inRange}，结论仍是「异常」`, await readState(page, item.id), { 结论: 'abnormal', 说明: tagText });
  await context.close();
}

/** 戊组：提交前预检（工单 #71①）。 */
async function groupPrecheckBeforeSend(browser) {
  console.log('戊组　提交前预检：缺项当场指出来、不发请求；补全后照常提交');
  // 关掉脚本的浏览器：没有预检，空表照常发给服务端，服务端退回并说明（先做这一步，这时设备本班还没有记录）
  let { context, page } = await newPhone(browser, { javaScriptEnabled: false });
  let counter = countSubmitRequests(page);
  await openFillPage(page, tokenPrecheck);
  await page.locator('#fill-form button[type=submit]').click();
  await page.waitForLoadState();
  const refusal = await page.locator('#problem').count() ? (await page.locator('#problem').textContent()).trim() : '';
  expectState('关掉脚本：空表照常发给服务端，由服务端退回并说明', { 已发提交请求: counter.sent, 服务端提示: refusal }, { 已发提交请求: 1, 服务端提示: /签上你的姓名/ });
  await context.close();

  ({ context, page } = await newPhone(browser));
  counter = countSubmitRequests(page);
  await openFillPage(page, tokenPrecheck);
  const item = await findNumericItem(page);
  const allIds = await page.locator('[data-item]').evaluateAll((nodes) => nodes.map((n) => n.id.replace('item-', '')));
  const names = await page.locator('[data-item]').evaluateAll((nodes) => nodes.map((n) => n.dataset.name));
  const itemTips = names.map((name, index) => `「${name}」还没选「正常/异常」${allIds[index] === item.id ? '（数值项填上实测值也行）' : ''}`);
  const plateTip = '还没拍设备标识牌（铭牌）照片：本班第一次提交必须拍';
  const signerTip = '还没签名：请在这里签上你的姓名';
  const same = (actual, expected) => JSON.stringify(actual) === JSON.stringify(expected);
  // 页面上还没有任何标记
  let state = await readPrecheck(page, counter);
  expectState('刚打开页面，没点提交前不标任何缺项', state, { 已发提交请求: 0, 汇总: '', 描红框数: 0 });

  state = await tapSubmitAndReadPrecheck(page, counter);
  let wanted = [plateTip, ...itemTips, signerTip];
  expectState('空表点提交：一个请求都不发，缺的各处按页面顺序列全并滚到第一处（铭牌照）',
    { ...state, 标出齐全: same(state.标出, wanted) },
    { 已发提交请求: 0, 标出齐全: true, 汇总: `这次没有发送：还有 ${wanted.length} 处要先补上（点一下跳过去）`, 描红框数: wanted.length, 第一处在屏幕内: true, 进度框: false });

  await page.setInputFiles('input[name=plate_file]', { name: 'plate.jpg', mimeType: 'image/jpeg', buffer: TINY_JPEG });
  state = await readPrecheck(page, counter);
  wanted = [...itemTips, signerTip];
  expectState('拍上铭牌照，铭牌那一处的标记当场消掉', { ...state, 标出齐全: same(state.标出, wanted) }, { 已发提交请求: 0, 标出齐全: true, 描红框数: wanted.length });

  await typeValue(page, item.id, item.inRange);
  for (const id of allIds.filter((id) => id !== item.id)) await tapStatus(page, id, 'normal');
  state = await readPrecheck(page, counter);
  expectState('数值项填上实测值（系统自动选「正常」）、其余项点「正常」：只剩签名',
    { ...state, 标出齐全: same(state.标出, [signerTip]), 数值项结论: (await readState(page, item.id)).结论, 数值项自动标记: (await readState(page, item.id)).自动标记 },
    { 已发提交请求: 0, 标出齐全: true, 描红框数: 1, 数值项结论: 'normal', 数值项自动标记: '1' });

  // 签名框只敲空白（半角空格 + 全角空格）：服务端去掉首尾空白后是空的，页面同样算没签
  await page.locator('#signer').fill(' \u3000');
  state = await tapSubmitAndReadPrecheck(page, counter);
  expectState('签名只敲了空白再点提交：仍不发，跳到签名框并落下光标',
    { ...state, 标出齐全: same(state.标出, [signerTip]) },
    { 已发提交请求: 0, 标出齐全: true, 第一处在屏幕内: true, 光标: 'signer' });

  await page.locator('#signer').fill('测试员乙');
  state = await readPrecheck(page, counter);
  expectState('签上姓名：标记全部消掉、汇总收起', state, { 已发提交请求: 0, 汇总: '', 描红框数: 0 });
  await page.locator('#fill-form button[type=submit]').click();
  await page.waitForURL(/\/r\//);
  let receipt = (await page.textContent('body')).replace(/\s+/g, ' ');
  expectState('补全后点提交：只发一次请求，拿到收据', { 已发提交请求: counter.sent, 提交成功: receipt.includes('提交成功') }, { 已发提交请求: 1, 提交成功: true });

  // 原手机再打开：改单页（不出铭牌上传项），不勾「确认按修改处理」就点提交
  await openFillPage(page, tokenPrecheck);
  const confirmTip = '本班已提交过：要修改，请先勾选「确认按修改处理」';
  state = await tapSubmitAndReadPrecheck(page, counter);
  expectState('改单页没勾「确认按修改处理」点提交：不发，只标出勾选框（改单不要求重拍铭牌）',
    { ...state, 标出齐全: same(state.标出, [confirmTip]), 有铭牌上传项: (await page.locator('input[name=plate_file]').count()) > 0 },
    { 已发提交请求: 1, 标出齐全: true, 描红框数: 1, 第一处在屏幕内: true, 光标: 'confirm_modify', 有铭牌上传项: false });
  await page.locator('input[name=confirm_modify]').check();
  state = await readPrecheck(page, counter);
  expectState('勾上确认：标记消掉', state, { 汇总: '', 描红框数: 0 });
  await page.locator('#fill-form button[type=submit]').click();
  await page.waitForURL(/\/r\//);
  receipt = (await page.textContent('body')).replace(/\s+/g, ' ');
  expectState('勾上后提交：再发一次请求，收据是第 2 版', { 已发提交请求: counter.sent, 第2版: receipt.includes('第 2 版') }, { 已发提交请求: 2, 第2版: true });
  await context.close();
}

/** 让下一次点检提交「服务器收妥了、响应却没回到手机」：请求照常送到服务器，应答（连同修改凭证 Cookie）丢掉，页面只看到网络出错。 */
async function loseNextSubmitResponse(context, page) {
  await page.route(/\/submit$/, async (route) => {
    await route.fetch(); // 服务器这时已经收下并入库
    await context.clearCookies(); // 应答没回到手机：凭证也就没有到手（这个测试环境里手机没有别的 Cookie）
    await route.abort('connectionreset');
  }, { times: 1 });
}

/** 记下这部手机发出的取回凭证请求（地址与请求体），以及每次整页跳转拿到的页面是哪一种。 */
function watchRecovery(page) {
  const seen = { requests: [], pages: [] };
  page.on('request', (request) => {
    if (/\/recover-edit/.test(request.url())) seen.requests.push({ 方法: request.method(), 地址: new URL(request.url()).pathname + new URL(request.url()).search, 请求体: request.postData() || '' });
  });
  page.on('response', async (response) => {
    if (!response.request().isNavigationRequest() || response.status() !== 200) return;
    const html = await response.text().catch(() => '');
    seen.pages.push(html.includes('id="supplement-form"') ? '补充上报页' : html.includes('id="fill-form"') ? '填表页' : html.includes('id="receipt-next"') ? '收据页' : '其他');
  });
  return seen;
}

/** 己组：刷新后取回修改凭证（工单 #79③）。 */
async function groupRecoverEditAfterRefresh(browser) {
  console.log('己组　响应丢了又刷新：凭本机草稿里的提交编号自动找回修改权');
  const { context, page } = await newPhone(browser);
  const counter = countSubmitRequests(page);
  const seen = watchRecovery(page);
  await openFillPage(page, tokenRecover);
  const item = await findNumericItem(page);
  const otherIds = await page.locator('[data-item]').evaluateAll((nodes, numericId) => nodes.map((n) => n.id.replace('item-', '')).filter((id) => id !== numericId), item.id);
  await typeValue(page, item.id, item.inRange);
  for (const id of otherIds) await tapStatus(page, id, 'normal');
  await page.setInputFiles('input[name=plate_file]', { name: 'plate.jpg', mimeType: 'image/jpeg', buffer: TINY_JPEG });
  await page.locator('#signer').fill('测试员丙');
  const draftKey = await page.locator('#fill-form').evaluate((form) => 'draft:' + form.dataset.draftKey);
  const thisShift = draftKey.slice(draftKey.lastIndexOf(':') + 1);
  const prefix = draftKey.slice(0, draftKey.length - `fill:${thisShift}`.length);
  const submitId = await page.locator('input[name=submit_id]').inputValue();
  expectState('页面生成的提交编号是够长的随机编号', { 编号长度够: submitId.length >= 32, 形如UUID: /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(submitId) }, { 编号长度够: true, 形如UUID: true });

  // 提交：服务器收妥，响应丢了
  await loseNextSubmitResponse(context, page);
  await page.locator('#fill-form button[type=submit]').click();
  await page.locator('#upload-status', { hasText: '网络中断' }).waitFor();
  const afterLoss = await page.evaluate((key) => {
    const draft = JSON.parse(localStorage.getItem(key) || '{}');
    return { 页面提示: document.getElementById('upload-status').textContent.slice(0, 12), 草稿记下发出去的编号: draft.sent_submit_id || '', 发出后改过: !!draft.changed_after_send };
  }, draftKey);
  expectState('提交被服务器收妥但响应丢了：页面只看到「网络中断」，草稿里记着发出去的提交编号',
    { 已发提交请求: counter.sent, ...afterLoss, 编号相符: afterLoss.草稿记下发出去的编号 === submitId },
    { 已发提交请求: 1, 页面提示: /网络中断/, 编号相符: true, 发出后改过: false });

  // 别的手机（没有那个编号）刷新：停在补充上报页，不发取回请求
  const other = await newPhone(browser);
  const otherSeen = watchRecovery(other.page);
  await other.page.goto(`${baseUrl}/f/${tokenRecover}?shift=${thisShift}`);
  await other.page.waitForTimeout(NOT_SENT_WAIT_MS);
  expectState('别的手机打开同一班：只有补充上报页，不去换凭证',
    { 页面: otherSeen.pages.join('→'), 取回请求数: otherSeen.requests.length, 提示可见: await other.page.locator('#edit-recovery').isVisible() },
    { 页面: '补充上报页', 取回请求数: 0, 提示可见: false });
  await other.context.close();

  // 收据页清草稿的范围：先在本机放几份别的草稿（过期班次的、本班补充上报的、别的还能填的班次的）
  const otherOpenShift = await page.locator('.shiftbar a').evaluateAll((links, mine) => links.map((a) => new URL(a.href).searchParams.get('shift')).find((value) => value && value !== mine) || '', thisShift);
  const staleKey = `${prefix}fill:2020-01-01.early`;
  const supplementKey = `${prefix}supplement:${thisShift}`;
  const otherOpenKey = otherOpenShift ? `${prefix}fill:${otherOpenShift}` : '';
  await page.evaluate((keys) => keys.filter(Boolean).forEach((key) => localStorage.setItem(key, '{"signer":"别的草稿"}')), [staleKey, supplementKey, otherOpenKey]);

  // 操作者刷新：落到补充上报页 → 页面自己换回凭证 → 转到收据页
  seen.pages.length = 0;
  await page.goto(`${baseUrl}/f/${tokenRecover}?shift=${thisShift}`);
  await page.waitForURL(/\/r\//);
  await page.locator('#edit-recovered').waitFor();
  let receipt = (await page.textContent('body')).replace(/\s+/g, ' ');
  const request = seen.requests[0] || {};
  expectState('刷新后自动找回：经补充上报页换回凭证，转到那次提交的收据并提示',
    { 页面: seen.pages.join('→'), 取回请求数: seen.requests.length, 方法: request.方法, 地址: request.地址, 编号在请求体里: request.请求体 === `submit_id=${submitId}`,
      提示: (await page.locator('#edit-recovered').textContent()).trim(), 提交成功: receipt.includes('提交成功'), 第1版: receipt.includes('第 1 版') },
    { 页面: '补充上报页→收据页', 取回请求数: 1, 方法: 'POST', 地址: `/f/${tokenRecover}/recover-edit`, 编号在请求体里: true,
      提示: /^已找回你这台手机的修改权。上一次提交其实已经收妥/, 提交成功: true, 第1版: true });
  const drafts = await page.evaluate((keys) => Object.fromEntries(Object.entries(keys).map(([name, key]) => [name, key ? localStorage.getItem(key) !== null : null])),
    { 本班填表草稿: draftKey, 过期班次的草稿: staleKey, 本班补充上报草稿: supplementKey, 别的可填班次的草稿: otherOpenKey });
  if (!otherOpenShift) console.log('  （此刻只有一个班次可选，「别的还能填的班次的草稿留着」这一项跳过；在换班前后一小时内跑可以覆盖到）');
  expectState('收据页清草稿：这一班的填表草稿与过期班次的清掉，还能填的留着', drafts,
    { 本班填表草稿: false, 过期班次的草稿: false, 本班补充上报草稿: true, ...(otherOpenShift ? { 别的可填班次的草稿: true } : {}) });

  // 凭证确实回来了：再打开是改单页。这次改个数、勾确认后提交，响应又丢了，之后又改了内容再刷新
  await openFillPage(page, tokenRecover);
  expectState('换回凭证后再打开：是改单页', { 改单表: (await page.locator('input[name=confirm_modify]').count()) > 0 }, { 改单表: true });
  await typeValue(page, item.id, item.inRangeOther);
  await page.locator('input[name=confirm_modify]').check();
  await loseNextSubmitResponse(context, page);
  await page.locator('#fill-form button[type=submit]').click();
  await page.locator('#upload-status', { hasText: '网络中断' }).waitFor();
  await typeValue(page, item.id, item.inRange); // 发出去之后又改了内容（还没保存到服务器）
  seen.pages.length = 0;
  seen.requests.length = 0;
  await page.goto(`${baseUrl}/f/${tokenRecover}?shift=${thisShift}`);
  await page.locator('#edit-recovered').waitFor();
  await dismissGuide(page);
  expectState('发出去之后又改过内容再刷新：换回凭证后转到改单页，草稿（后改的值）恢复，提示去核对',
    { 页面: seen.pages.join('→'), 取回请求数: seen.requests.length, 提示: (await page.locator('#edit-recovered').textContent()).trim(),
      实测值: (await readState(page, item.id)).实测值, 草稿已恢复提示: await page.locator('#draft-restored').isVisible() },
    { 页面: '补充上报页→填表页', 取回请求数: 1, 提示: /^已找回你这台手机的修改权。上一次提交其实已经收妥。.*核对后/, 实测值: item.inRange, 草稿已恢复提示: true });
  // 照 #62① 的口径：带原提交编号再交，服务器认出「上次已收妥、之后改过」，不冒充成功；点「按修改提交」存成新版本
  await page.locator('#fill-form button[type=submit]').click();
  await page.locator('#retry-button', { hasText: '按修改提交' }).waitFor();
  const told = (await page.locator('#upload-status').textContent()).trim();
  await page.locator('#retry-button').click();
  await page.waitForURL(/\/r\//);
  receipt = (await page.textContent('body')).replace(/\s+/g, ' ');
  expectState('在改单页再交：服务器说明上次已收妥、改的还没存，点「按修改提交」后存成第 3 版',
    { 服务器说明: told.slice(0, 14), 第3版: receipt.includes('第 3 版'), 找回提示不再出现: !(await page.locator('#edit-recovered').isVisible()) },
    { 服务器说明: /上一次提交其实已经收妥/, 第3版: true, 找回提示不再出现: true });
  await context.close();
}

(async () => {
  const browser = await chromium.launch();
  try {
    await groupHandPickedAbnormalStays(browser);
    await groupAutoAbnormalFollowsValue(browser);
    await groupHandPickedNormalSeesAlert(browser);
    await groupNoteAndTagCountAsOperator(browser);
    await groupPrecheckBeforeSend(browser);
    await groupRecoverEditAfterRefresh(browser);
  } finally {
    await browser.close();
  }
  if (failed > 0) {
    console.log(`有 ${failed} 项不符（通过 ${passed} 项）`);
    process.exit(1);
  }
  console.log(`全部通过（${passed} 项）`);
})().catch((error) => {
  console.error(`检查中断：${error.message}`);
  process.exit(1);
});
