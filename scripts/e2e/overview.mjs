// 首页：到期栏的默认态、折叠、窗口档位、不提醒的条目、算不出到期日的点名、支出折算与缺项点名。
export default async function (t) {
  const { APP, sleep, post, put, patch, raw, mk, items, check, day, send, evl, shot, waitFor } = t;
  /* 1. 即将到期默认态 */
  const ov = await (await fetch(APP + 'api/overview')).json();
  const expShown = ov.upcoming.filter(u => u.days_left <= 30).length;
  const expHidden = ov.upcoming.length - expShown;
  check('默认窗口 30 天', await evl(`document.querySelector('#up-window').value`) === '30');
  check('开页那一轮到期栏播入场动画', await evl(`(() => {
    const li = document.querySelector('#up-list li');
    return !!li && getComputedStyle(li).animationName === 'rise';
  })()`) === true);
  check(`窗口内 ${expShown} 项`, await evl(`document.querySelectorAll('#up-list li').length`) === expShown);
  check('更远期提示', (await evl(`document.querySelector('#up-more').textContent`)).includes(`还有 ${expHidden} 项`));
  check('主宽度 1400', await evl(`getComputedStyle(document.querySelector('main')).maxWidth`) === '1400px');

  /* 1b. 概览大数字与三十天横轴：横轴只放 30 天内（含逾期）的项，同一泳道里的标签互不遮挡 */
  const in30 = ov.upcoming.filter(u => u.days_left <= 30);
  check('横轴放的是 30 天内与逾期的项', await evl(`document.querySelectorAll('#up-timeline .tl-it').length`) === in30.length);
  check('概览：30 天内到期数', await evl(`+document.querySelector('#ov-soon').textContent`) === in30.filter(u => u.days_left >= 0).length);
  const overN = in30.filter(u => u.days_left < 0).length;
  check('概览：逾期数，有逾期才标警示色', await evl(`+document.querySelector('#ov-over').textContent`) === overN
    && await evl(`document.querySelector('#ov-over').classList.contains('hot')`) === overN > 0);
  const clash = await evl(`(() => {
    const labs = [...document.querySelectorAll('#up-timeline .tl-lab')].map(l => l.getBoundingClientRect());
    return labs.flatMap((a, i) => labs.slice(i + 1).filter(b => Math.abs(a.top - b.top) < 4 && a.left < b.right && b.left < a.right)).length;
  })()`);
  check('横轴同一泳道里的标签互不遮挡', clash === 0, clash);
  // 月相：亮面＝本期还剩多少。刚续过是满月、到期日暗面涂满、逾期涂成警示色
  const moons = await evl(`(() => {
    const row = (left, total) => ({ days_left: left, due: '2026-03-31', last_renewed: new Date(Date.UTC(2026, 2, 31 - total)).toISOString().slice(0, 10) });
    return { fresh: moonSvg(1), due: moonSvg(0), part: leftBar(row(6, 30)), over: leftBar(row(-2, 30)), early: leftBar(row(40, 30)) };
  })()`);
  check('刚续过是满月（没有暗面），到期日暗面涂满', !moons.fresh.includes('<path') && moons.due.includes('<path'), JSON.stringify(moons));
  check('剩余天数一格画月相并写「剩几天 / 本期几天」', moons.part.includes('class="moon"') && moons.part.includes('本期还剩 20%') && moons.part.includes('</svg>6 / 30</span>'),
    moons.part);
  check('超期的月相用警示色', moons.over.includes('moon over') && moons.over.includes('已超期 2 天'), moons.over);
  check('本期还没开始的照样写「剩 / 本期」并画满月', moons.early.includes('</svg>40 / 30</span>')
    && moons.early.includes('本期还剩 100%') && !moons.early.includes('<path'), moons.early);
  // 亮面比暗面亮，深浅两套都一样：原来借正文色涂暗面，深色下涂白的暗面反倒像亮着的月亮
  const moonLight = () => evl(`(() => {
    const d = document.createElement('div'); d.insertAdjacentHTML('beforeend', moonSvg(0.5)); document.body.append(d);
    const fill = s => { const el = d.querySelector(s); return el ? getComputedStyle(el).fill : ''; };
    const lum = c => { const m = c.match(/[\\d.]+/g); if (!m) return -1;
      const [r, g, b] = m.slice(0, 3).map(v => (v /= 255, v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4));
      return 0.2126 * r + 0.7152 * g + 0.0722 * b; };
    const out = { lit: fill('.m-lit'), shade: fill('.m-sh') }; d.remove();
    return { ...out, ok: lum(out.lit) > lum(out.shade) && lum(out.shade) >= 0 };
  })()`);
  const lightMoon = await moonLight();
  await send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: 'dark' }] });
  await waitFor(`document.documentElement.dataset.theme === 'dark'`);
  const darkMoon = await moonLight();
  await send('Emulation.setEmulatedMedia', { features: [] });
  await waitFor(`document.documentElement.dataset.theme === 'light'`);
  check('月相的亮面比暗面亮，深浅两套读法一致', lightMoon.ok && darkMoon.ok, JSON.stringify({ lightMoon, darkMoon }));
  // 算不出的金额照样占一行、写成 —：原来 toFixed 一抛，首页支出这块整个不显示
  const oddTotals = await evl(`(() => {
    const keep = state.overview.totals;
    state.overview.totals = [{ currency: 'CNY', monthly: null, annual: null }, ...keep];
    let out;
    try { renderTotals(); out = document.querySelector('#totals').textContent.replace(/\\s+/g, ' '); }
    catch (e) { out = 'threw: ' + e.message; }
    state.overview.totals = keep;
    renderTotals();
    return out;
  })()`);
  check('算不出的月支出写成 —，整块照常显示', oddTotals.includes('— CNY') && !oddTotals.startsWith('threw'), oddTotals);
  // 窄屏放不下名字：横轴退成只放图标
  await send('Emulation.setDeviceMetricsOverride', { width: 390, height: 844, deviceScaleFactor: 2, mobile: true });
  check('窄屏横轴只放图标', await waitFor(`document.querySelector('#up-timeline').classList.contains('compact')
    && !document.querySelector('#up-timeline .tl-nm') && document.querySelectorAll('#up-timeline .tl-it .slogo').length === ${in30.length}`));
  await send('Emulation.setDeviceMetricsOverride', { width: 1600, height: 1000, deviceScaleFactor: 2, mobile: false });
  await waitFor(`!document.querySelector('#up-timeline').classList.contains('compact')`);
  await shot('01-desktop-default');


  /* 2. 折叠：整个标题就是按钮；左栏的窗口档位与图例说的是收起来的内容，一并收起才真省高度 */
  const panelH = () => evl(`Math.round(document.querySelector('#up-panel').getBoundingClientRect().height)`);
  const sideShown = () => evl(`!document.querySelector('#up-panel .sec-ctl').hidden && !document.querySelector('#up-legend').hidden`);
  const openH = await panelH();
  await evl(`document.querySelector('#up-toggle').click()`);
  await sleep(700);
  check('折叠 class', await evl(`document.querySelector('#up-panel').classList.contains('folded')`) === true);
  check('折叠时左栏的窗口档位与图例一并收起', await sideShown() === false);
  const foldH = await panelH();
  check('折叠后到期栏只剩标题与摘要的高度', foldH < 160, `${openH} → ${foldH}`);
  const sumTxt = await evl(`document.querySelector('#up-summary').textContent`);
  check('折叠摘要', sumTxt.includes('Netflix'), sumTxt);
  check('摘要紧急色', await evl(`document.querySelector('#up-summary').classList.contains('hot')`) === true);
  await shot('02-folded');
  await evl(`document.querySelector('#up-title button').click()`);
  await sleep(500);
  check('标题点击展开', await evl(`document.querySelector('#up-panel').classList.contains('folded')`) === false);
  check('展开后左栏回来', await sideShown() === true);


  /* 3. 窗口调整写服务端 */
  await evl(`(() => { const s = document.querySelector('#up-window'); s.value = '90'; s.dispatchEvent(new Event('change')); })()`);
  await sleep(400);
  check('90 天窗口 7 项', await evl(`document.querySelectorAll('#up-list li').length`) === 7);
  const st1 = await (await fetch(APP + 'api/settings')).json();
  check('设置写服务端', st1['ui.upcoming_days'] === '90');
  // 每次写入后的刷新都整列重新浮起，看着像整页重载：入场只在开页那一轮
  check('之后的刷新不再重放入场动画', await evl(`(() => {
    const li = document.querySelector('#up-list li');
    return !!li && getComputedStyle(li).animationName === 'none';
  })()`) === true);
  // 错峰延迟按序号累加，长列表末尾要干等一秒多：封顶。造 20 项、按开页那一轮渲染，量最后一项
  const lastDelay = await evl(`(() => {
    const real = state.overview;
    state.overview = { ...real, upcoming: Array.from({ length: 20 }, (_, i) => ({ ...real.upcoming[0], id: 90000 + i, days_left: 1 })) };
    upIntro = true;
    renderUpcoming();
    const d = parseFloat(getComputedStyle(document.querySelector('#up-list li:last-child')).animationDelay);
    state.overview = real;
    renderUpcoming();
    return d;
  })()`);
  check('入场错峰封顶，第 20 项不晚于 0.6 秒起步', lastDelay <= 0.6, lastDelay);
  // 存不上时退回原档：界面停在新档、刷新后却回到旧档，用户会以为改成功了
  const rolled = await evl(`(async () => {
    const real = api, before = state.upWindow;
    api = () => Promise.reject(new Error('注入：存不上'));
    try { await setUpWindow(before === '7' ? '14' : '7'); } finally { api = real; }
    const t = document.querySelector('#toast');
    const out = [before, state.upWindow, document.querySelector('#up-window').value, t.classList.contains('err')];
    clearTimeout(t._h); t.hidden = true; t.classList.remove('err');
    return out;
  })()`);
  check('窗口存不上时退回原档并报错', rolled[1] === rolled[0] && rolled[2] === rolled[0] && rolled[3] === true,
    JSON.stringify(rolled));


  /* 16. hidden 属性回归（全局 [hidden]{display:none!important} 不能被 display 规则盖掉，
     历史上媒体海报墙就是这么翻车的；这里用到期栏的「更远期还有 N 项」当探针） */
  await evl(`(() => { const s = document.querySelector('#up-window'); s.value = 'all'; s.dispatchEvent(new Event('change')); })()`);
  await sleep(500);
  check('窗口=全部时「更远期」按 hidden 属性隐藏',
    await evl(`document.querySelector('#up-more').hasAttribute('hidden')`) === true
    && await evl(`getComputedStyle(document.querySelector('#up-more')).display`) === 'none');
  // 「全部」不是整数：服务端拒掉它的话界面当场正确、刷新就回旧窗口
  const stAll = await (await fetch(APP + 'api/settings')).json();
  check('窗口=全部落到了服务端', stAll['ui.upcoming_days'] === 'all', stAll['ui.upcoming_days']);
  // 下拉的每一档服务端都得收下：前端再加一档、服务端没跟，就在这里红
  for (const w of await evl(`[...document.querySelectorAll('#up-window option')].map(o => o.value)`)) {
    check(`到期窗口档位 ${w} 服务端收下`, (await put('/api/settings', { 'ui.upcoming_days': w })).ok);
  }
  await evl(`(() => { const s = document.querySelector('#up-window'); s.value = '7'; s.dispatchEvent(new Event('change')); })()`);
  await sleep(500);
  check('窗口收窄后「更远期」出现',
    await evl(`getComputedStyle(document.querySelector('#up-more')).display`) !== 'none');
  // 同屏既说「朔日无账」又说「还有 N 项」读着矛盾：窗口外还有项时只留后者
  const bothMsg = await evl(`(() => {
    const save = state.overview.upcoming;
    state.overview.upcoming = [{ kind: 'subs', id: 1, name: '远期', due: '2030-01-01', days_left: 900, verb: '续费', cycle: 'Annual' }];
    renderUpcoming();
    const out = { empty: !document.querySelector('#up-empty').hidden, more: !document.querySelector('#up-more').hidden };
    state.overview.upcoming = save;
    renderUpcoming();
    return out;
  })()`);
  check('窗口内无项但更远期有项时不显示空态', bothMsg.empty === false && bothMsg.more === true, JSON.stringify(bothMsg));
  check('日期列不折行', await evl(
    `getComputedStyle(document.querySelector('#subs-body td[data-k="next_renewal"]')).whiteSpace`) === 'nowrap');


  /* 17.5. 状态语义关掉提醒的条目（Ending＝到期不续）在到期栏里要看得出区别：
     engine 一直随 upcoming 下发 muted，界面此前完全没用它，于是「不续」和「该续」长得一样。 */
  await send('Emulation.setEmulatedMedia', { features: [] });
  await sleep(250);
  await evl(`setUpWindow('all')`); // HostB（Ending）到期在 61 天后，默认 30 天窗口看不到
  await evl(`if (state.upFolded) toggleUpFold()`); // 上一段把到期栏折起来了，展开才看得见也才截得到
  await sleep(700);
  // 量的是渲染出来的透明度（行 × 子元素），只看 class 的话淡化被动画盖掉也照样绿；等入场动画走完再量
  await waitFor(`document.getAnimations().every(a => a.effect.getComputedTiming().iterations === Infinity || a.playState !== 'running')`);
  const quiet = await evl(`(() => {
    const li = [...document.querySelectorAll('#up-list li')];
    const b = li.find(x => x.textContent.includes('HostB'));
    const n = li.find(x => x.textContent.includes('Netflix'));
    const fade = x => x ? +getComputedStyle(x).opacity * +getComputedStyle(x.querySelector('.what')).opacity : -1;
    return {
      bFade: fade(b), nFade: fade(n),
      bQuiet: !!b?.classList.contains('quiet'),
      bMeta: b?.querySelector('.meta')?.textContent || '',
      bDays: b ? getComputedStyle(b.querySelector('.days')).color : '',
      nQuiet: !!n?.classList.contains('quiet'),
    };
  })()`);
  check('不提醒的条目在到期栏里淡下去', quiet.bQuiet === true && quiet.bFade > 0 && quiet.bFade < 0.7, JSON.stringify(quiet));
  check('并且在小字里注明不提醒', quiet.bMeta.includes('不提醒'), quiet.bMeta);
  check('照常提醒的条目不受影响', quiet.nQuiet === false && quiet.nFade === 1, JSON.stringify(quiet));
  await shot('11-quiet-item');


  /* 17.24. 算不出到期日的条目要被点名，而不是从时间线上静默消失。 */
  const undRow = (await (await fetch(`${APP}api/collections/subs/items`)).json())
    .find(r => r.status === 'Active' && r.next_renewal);
  await patch(`/api/items/${undRow.id}`, { ...undRow, next_renewal: '' });
  await evl(`loadAll()`);
  await sleep(900);
  const undOv = await (await fetch(APP + 'api/overview')).json();
  check('接口把它列进 undated 而不是丢掉',
    undOv.undated.some(x => x.id === undRow.id && x.missing === '到期日'), JSON.stringify(undOv.undated));
  check('它确实不在到期时间线上（所以才必须点名）',
    !undOv.upcoming.some(x => x.kind === 'subs' && x.id === undRow.id));
  check('首页点名了它',
    await evl(`!document.querySelector('#up-undated').hidden`) === true
    && (await evl(`document.querySelector('#up-undated').textContent`)).includes(undRow.name));
  await patch(`/api/items/${undRow.id}`, undRow);
  await evl(`loadAll()`);
  await sleep(900);
  check('日期填回去之后提示消失',
    await evl(`document.querySelector('#up-undated').hidden`) === true);


  /* 17.25. 点名不能被折叠藏住：折叠状态记在本机、下次开页还是折着的，折起来就看不见的点名
     等于没有。状态不上时间线（新建默认的 Planned）而有到期日的条目，同样要点名。 */
  await patch(`/api/items/${undRow.id}`, { next_renewal: '' });
  const planned = await mk('subs', { name: '计划中的订阅', next_renewal: day(20) }); // 不带 status＝新建默认
  await evl(`loadAll()`);
  await sleep(900);
  await evl(`if (!state.upFolded) toggleUpFold()`);
  await sleep(700);
  // 用命中测试判「看得见」：折叠容器里的元素 hidden 仍是 false、盒子也有高度，只是被裁掉了
  const seenNotes = await evl(`(() => {
    const seen = sel => {
      const el = document.querySelector(sel);
      if (el.hidden) return '';
      el.scrollIntoView({ block: 'center' });
      const r = el.getBoundingClientRect();
      return el.contains(document.elementFromPoint(r.left + Math.min(20, r.width / 2), r.top + r.height / 2))
        ? el.textContent : '';
    };
    return { und: seen('#up-undated'), off: seen('#up-off') };
  })()`);
  check('折叠后仍看得见「算不出到期日」的点名', seenNotes.und.includes(undRow.name), JSON.stringify(seenNotes));
  check('有到期日的 Planned 条目被点名，并说出它的状态',
    seenNotes.off.includes('计划中的订阅') && seenNotes.off.includes('Planned'), JSON.stringify(seenNotes));
  await shot('11b-folded-notes');
  await evl(`toggleUpFold()`);
  await sleep(700);
  // 时间线空着而下面有点名时，不能同屏再说「诸项安然」
  const calm = await evl(`(() => {
    const save = state.overview.upcoming;
    state.overview.upcoming = [];
    renderUpcoming();
    const shown = !document.querySelector('#up-empty').hidden;
    state.overview.upcoming = save;
    renderUpcoming();
    return shown;
  })()`);
  check('有点名时不显示「诸项安然」', calm === false);
  await patch(`/api/items/${undRow.id}`, undRow);
  await raw(`/api/items/${planned.id}`, 'DELETE');
  await evl(`loadAll()`);
  await sleep(900);
  check('改回之后两条点名都消失',
    await evl(`document.querySelector('#up-undated').hidden && document.querySelector('#up-off').hidden`) === true);


  /* 状态不在所属库词表里的条目：写入口照收（导入要能先进来），语义只能回落，首页要点名；
     大小写不同而能唯一对上词表的，写入口直接换成词表写法，不点名。 */
  const trial = await mk('subs', { name: '试用中的订阅', status: 'Trial' });
  const spelled = await mk('subs', { name: '小写状态', status: 'active' });
  await evl(`loadAll()`);
  check('词表外的状态被点名，并说出它', await waitFor(`(() => {
    const el = document.querySelector('#up-unknown');
    return !el.hidden && el.textContent.includes('试用中的订阅') && el.textContent.includes('Trial');
  })()`), await evl(`document.querySelector('#up-unknown').textContent`));
  check('对得上词表的不点名', !(await evl(`document.querySelector('#up-unknown').textContent`)).includes('小写状态'));
  check('只有这条点名时也不说「诸项安然」', await evl(`(() => {
    const save = state.overview;
    state.overview = { ...save, upcoming: [], undated: [], off_timeline: [] };
    renderUpcoming();
    const shown = !document.querySelector('#up-empty').hidden;
    state.overview = save;
    renderUpcoming();
    return shown;
  })()`) === false);
  await patch(`/api/items/${trial.id}`, { status: 'Active' });
  await evl(`loadAll()`);
  check('改成词表里的值之后点名消失', await waitFor(`document.querySelector('#up-unknown').hidden`));
  for (const x of [trial, spelled]) await raw(`/api/items/${x.id}`, 'DELETE');
  await evl(`loadAll()`);


  // 这一段拿一条 USD 行做「存的仍是原币」的对照
  const fx_curRow = (await items('subs')).find(r => r.currency === 'USD');
  /* 17.21. 统一币种显示：折算只在呈现层，原币一律不动。 */
  const fx_fx0 = await (await fetch(APP + 'api/fx')).json();
  check('/api/fx 给出内置平均汇率', typeof fx_fx0.rates?.CNY === 'number' && fx_fx0.rates.USD === 1);
  check('默认不折算（这是按需出网，不点就不发生）', fx_fx0.display === '' && fx_fx0.live.length === 0);
  check('内置表说明了取样区间', typeof fx_fx0.baseline_period === 'string' && fx_fx0.baseline_period.length > 0);
  // 打开折算：表格费用格变成折算值 + 原币小字
  await put('/api/settings', { 'fx.display': 'CNY' });
  await evl(`loadAll()`);
  await sleep(900);
  const fx_cellTxt = await evl(`[...document.querySelectorAll('#subs-body td[data-k="price"]')]
    .map(t => t.textContent).find(t => t.includes('CNY') && t.includes('USD')) || ''`);
  check('费用格显示折算值、原币退到小字', fx_cellTxt.startsWith('CNY') && fx_cellTxt.includes('USD'), fx_cellTxt);
  check('原币小字挂的是 .orig',
    await evl(`!!document.querySelector('#subs-body td[data-k="price"] .orig, #subs-body td[data-k="price"] .muted')`) === true);
  // 折算是算对的：拿汇率表自己验一遍，别只看"有个数"
  check('折算值与汇率表对得上', await evl(`(() => {
    const r = state.subs.find(x => x.currency === 'USD' && x.price != null);
    const want = (r.price / state.fx.rates.USD * state.fx.rates.CNY).toFixed(2);
    const td = document.querySelector('#subs-body tr[data-id="' + r.id + '"] td[data-k="price"]');
    return td.textContent.includes(want);
  })()`) === true);
  check('存的仍是原币', (await (await fetch(APP + 'api/collections/subs/items')).json())
    .find(r => r.id === fx_curRow.id)?.currency === 'USD');
  // 首页支出并成一笔
  check('月度支出并成一笔折算值', await evl(`document.querySelectorAll('#totals .cur').length`) === 1);
  check('并出来的那笔标的是显示币种',
    await evl(`document.querySelector('#totals .cur .code')?.textContent`) === 'CNY');
  check('支出小字说明了折算成什么',
    (await evl(`document.querySelector('#totals-hint').textContent`)).includes('CNY'));
  // 折不出来的币种要如实说，不能默默漏掉
  await post('/api/collections/subs/items',
    { name: '无汇率币种', status: 'Active', price: 5, currency: 'XTS', cycle: 'monthly', next_renewal: day(20) });
  await evl(`loadAll()`);
  await sleep(900);
  check('没有汇率的币种如实标注、不并入总额',
    await evl(`!document.querySelector('#totals-note').hidden
      && document.querySelector('#totals-note').textContent.includes('XTS')`) === true);
  check('折不出来的那格原样显示原币', await evl(`(() => {
    const r = state.subs.find(x => x.currency === 'XTS');
    const td = document.querySelector('#subs-body tr[data-id="' + r.id + '"] td[data-k="price"]');
    return td.textContent.includes('XTS');
  })()`) === true);
  await shot('23-fx-converted');
  // 设置页那一栏
  await evl(`openSettings()`);
  await sleep(600);
  check('设置页能选显示币种', await evl(`document.querySelector('#fx-display').value`) === 'CNY');
  check('说清楚了当前用的是内置平均汇率',
    (await evl(`document.querySelector('#fx-status').textContent`)).includes('内置平均汇率'));
  check('有手动拉取按钮', await evl(`!!document.querySelector('#fx-refresh')`) === true);
  await evl(`document.querySelector('#dlg-settings').close()`);
  // 收拾：关掉折算、删掉那条无汇率条目，后面的段落按原样算
  await put('/api/settings', { 'fx.display': '' });
  const fx_xts = (await (await fetch(APP + 'api/collections/subs/items')).json()).find(r => r.currency === 'XTS');
  await raw(`/api/items/${fx_xts.id}`, 'DELETE');
  await evl(`loadAll()`);
  await sleep(800);
  check('关掉折算后又是分币种显示',
    await evl(`document.querySelectorAll('#totals .cur').length`) >= 1
    && await evl(`document.querySelector('#totals-note').hidden`) === true);


  /* 17.34 ④ */
  // ④ 买断没有「每月多少」可言：缺币种也不该被点名——补了也照样不计入
  const lifeIt = await mk('subs', { name: '买断软件', status: 'Active', price: 49, cycle: 'lifetime' });
  const gapIt = await mk('subs', { name: '缺币种月付', status: 'Active', price: 9, cycle: 'monthly' });
  const ovGap = await (await fetch(APP + 'api/overview')).json();
  check('买断条目缺币种不进「没算进来」清单',
    !(ovGap.uncounted || []).some(x => x.id === lifeIt.id), JSON.stringify(ovGap.uncounted));
  check('同样缺币种的月付条目照旧点名（对照）',
    (ovGap.uncounted || []).some(x => x.id === gapIt.id && x.missing === '币种'), JSON.stringify(ovGap.uncounted));
  await raw(`/api/items/${lifeIt.id}`, 'DELETE');
  await raw(`/api/items/${gapIt.id}`, 'DELETE');


  /* 17.31 ③ */
  // ③ 有金额没币种的条目一分钱不进总额（engine::totals 要两样都在场才累加）。
  //    界面得点名，别让总额看着像"全都算进去了"
  await mk('subs', { name: '只填了金额', status: 'Active', cycle: 'monthly', next_renewal: day(9), price: 42 });
  await evl(`loadAll()`);
  await sleep(900);
  const nx_note = await evl(`document.querySelector('#totals-note').hidden ? '' : document.querySelector('#totals-note').textContent`);
  check('支出栏点名了"该计支出却没算进来"的条目',
    nx_note.includes('只填了金额') && nx_note.includes('缺币种'), nx_note);


}
