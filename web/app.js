const el = id => document.getElementById(id);
const set = (id, value) => { el(id).textContent = value };
const amount = (v, digits = 2) => v == null ? '—' : Number(v).toLocaleString('en-US', {minimumFractionDigits:2, maximumFractionDigits:digits});
const price = v => amount(v, 5);
const modes = {dry_run:'演练', paper:'模拟盘', live:'实盘'};
const states = {connecting:'正在连接', syncing:'正在对账', ready:'引擎已连接', offline:'交易暂停'};
let token = '', previous = '', loading = false;

async function request(path, options = {}) {
  const result = await fetch('/api/' + path, {...options, headers:{'X-Admin-Secret':token,'Content-Type':'application/json'}});
  if (result.status === 401) {
    if (el('editor').open) el('editor').close();
    if (el('gateway').open) el('gateway').close();
    if (!el('login').open) el('login').showModal();
    if (token) el('login').querySelector('p').textContent = '密钥无效';
    throw Error('请登录');
  }
  if (!result.ok) throw Error(await result.text() || '请求失败');
  return result.text();
}

function cell(row, value, note, cls) {
  const td = row.insertCell();
  td.textContent = value;
  if (cls) td.className = cls;
  if (note) td.appendChild(document.createElement('small')).textContent = note;
}

function empty(table, n, text) {
  const td = table.insertRow().insertCell();
  td.className = 'empty';
  td.colSpan = n;
  td.textContent = text;
}

function render({view:v,config:c,editable,vnc}) {
  const rows = v.stocks ?? c.stocks;
  const account = v.account ?? {};
  set('mode',modes[c.mode] + (c.embedded ? ' · 内置网关' : ''));
  el('mode').classList.toggle('live',c.mode === 'live');
  el('edit').hidden = !editable;
  el('vnc').hidden = !vnc;
  set('updated', v.updated ? new Date(v.updated*1000).toLocaleTimeString() + ' 更新' : '');
  set('state',states[v.state]);
  el('banner').classList.toggle('ok',v.state === 'ready' && !c.error);
  set('error',[v.error,v.retry_secs ? '自动重连中' : '',c.embedded && v.state === 'offline' && '请检查 Gateway 登录窗口或手机验证请求',c.error && '配置未生效 · ' + c.error].filter(Boolean).join(' · '));
  set('cost',amount(v.cost));
  set('cash',amount(account.cash));
  set('power',amount(account.buying_power));
  set('pending',v.stocks ? rows.filter(s => s.pending).length : '—');
  set('count',rows.length + ' 个已启用标的');
  set('limit','投入上限 ' + amount(v.limit));
  set('reserved','挂单预留 ' + amount(v.reserved));
  set('funds','可用资金 ' + amount(account.funds));
  el('bar').value = v.limit ? 100*(Number(v.cost)+Number(v.reserved))/Number(v.limit) : 0;
  const stocks=el('stocks'), trades=el('trades');
  stocks.replaceChildren();
  trades.replaceChildren();
  for (const s of rows) {
    const row=stocks.insertRow(), d=s.decision, p=s.pending;
    cell(row,s.symbol,s.con_id);
    cell(row,price(s.quote?.price),s.quote && new Date(s.quote.timestamp*1000).toLocaleTimeString());
    cell(row,s.position ?? '—',s.position ? '均价 ' + price(Number(s.cost) / s.position) : '');
    cell(row,(s.lots?.length ?? '—') + ' / ' + s.max_lots,s.lots?.map(l=>l.quantity+' × '+price(l.price)).join(' · '));
    cell(row,price(d?.buy),s.trail?.low && '低点 '+price(s.trail.low),'buy');
    cell(row,price(d?.sell),s.trail?.high && '高点 '+price(s.trail.high),'sell');
    cell(row,amount(d?.profit));
    const remaining=p && Math.max(0,p.submitted + v.order_timeout - v.updated);
    const signal=p ?? d?.signal;
    cell(row,s.reason ?? '等待同步',signal && (signal.side==='Buy'?'买 ':'卖 ')+(p?p.filled+'/':'')+signal.quantity+' × '+price(p?.limit ?? signal.price)+(p?' · '+remaining+'s':''));
  }
  if (!rows.length) empty(stocks,8,'暂无启用的标的');
  for (const t of v.trades ?? []) {
    const row=trades.insertRow();
    cell(row,t.time);
    cell(row,rows.find(s=>s.con_id===t.con_id)?.symbol ?? t.con_id);
    cell(row,t.side==='Buy'?'买入':'卖出',null,t.side.toLowerCase());
    cell(row,t.quantity);
    cell(row,price(t.price));
    cell(row,t.fee == null ? '—' : amount(t.fee,5)+' '+t.currency);
  }
  if (!v.trades?.length) empty(trades,6,v.stocks ? '暂无成交记录' : '等待账户同步');
}

async function refresh() {
  if (loading || el('login').open) return;
  loading=true;
  try {render(JSON.parse(await request('status')))}
  catch(e){set('state','面板未连接');set('error',e.message);el('banner').classList.remove('ok')}
  finally {loading=false}
}
el('refresh').onclick=refresh;
el('login').oncancel=e=>e.preventDefault();
el('login').onsubmit=e=>{
  e.preventDefault();
  token=el('secret').value;
  el('secret').value='';
  el('login').close();
  refresh();
};
el('edit').onclick=async()=>{
  try {
    previous=await request('config');
    el('raw').value=previous;
    el('editor').querySelector('p').textContent='';
    el('editor').showModal();
  } catch(e){set('error',e.message)}
};
el('close').onclick=()=>el('editor').close();
el('editor').onsubmit=async e=>{
  e.preventDefault();
  try {
    await request('config',{method:'PUT',body:JSON.stringify({raw:el('raw').value,previous})});
    el('editor').close();
    refresh();
  } catch(e){el('editor').querySelector('p').textContent=e.message}
};

const gateway=el('gateway'), connect=el('connect'), screenArea=el('screen');
const submit=connect.querySelector('button');
let RFB, desktop;
function resetGateway(message) {
  desktop=null;
  connect.reset();
  connect.hidden=false;
  screenArea.hidden=true;
  submit.disabled=!RFB;
  set('vncStatus',message);
}
el('vnc').onclick=async()=>{
  gateway.showModal();
  try {
    RFB=(await import('/novnc/core/rfb.js')).default;
    submit.disabled=false;
  } catch {
    set('vncStatus','无法加载 noVNC，请检查容器镜像和网络连接。');
  }
};
el('disconnect').onclick=()=>gateway.close();
gateway.onclose=()=>{
  desktop?.disconnect();
  resetGateway('');
};
connect.onsubmit=e=>{
  e.preventDefault();
  if (submit.disabled) return;
  submit.disabled=true;
  set('vncStatus','正在连接…');
  const socket=new WebSocket(location.origin.replace(/^http/,'ws')+'/api/vnc');
  if (token) socket.addEventListener('open',()=>socket.send(token),{once:true});
  try {
    desktop=new RFB(screenArea,socket,{credentials:{password:el('password').value}});
  } catch {
    socket.close();
    resetGateway('无法启动 noVNC，请使用 HTTPS 或本机地址访问。');
    return;
  }
  connect.reset();
  const client=desktop;
  let message='连接已断开，请重新连接。';
  client.scaleViewport=true;
  client.addEventListener('connect',()=>{
    connect.hidden=true;
    screenArea.hidden=false;
    client.focus();
  });
  client.addEventListener('securityfailure',()=>{ message='VNC 验证失败，请检查密码。' });
  client.addEventListener('disconnect',()=>{
    if (desktop!==client) return;
    resetGateway(message);
    el('password').focus();
  });
};
refresh();
setInterval(refresh,3000);
