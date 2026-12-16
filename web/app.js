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

function render({view:v,config:c,editable,vnc,longbridge}) {
  const rows = v.stocks ?? c.stocks;
  const account = v.account ?? {};
  set('mode',modes[c.mode] + (c.embedded ? ' · 内置网关' : ''));
  el('mode').classList.toggle('live',c.mode === 'live');
  el('edit').hidden = !editable;
  el('vnc').hidden = !vnc;
  set('updated', v.updated ? new Date(v.updated*1000).toLocaleTimeString() + ' 更新' : '');
  const lb = c.quote_source === 'longbridge' && longbridge;
  const expiry = lb?.expires_at && 'Token 到期 ' + new Date(lb.expires_at * 1000).toLocaleString();
  set('state',states[v.state] + (lb ? ' · 长桥行情' : ' · IBKR 行情'));
  const denied = rows.filter(s => s.market_error).length;
  const errors = [v.error,v.retry_secs && '自动重连中',lb?.token_error,lb?.quote_error,
    denied && denied + ' 个标的缺少 API 实时行情权限，请检查行情订阅和 API 确认书',
    c.error && '配置未生效 · ' + c.error].filter(Boolean);
  el('banner').classList.toggle('ok',v.state === 'ready' && !errors.length);
  set('error',errors.join(' · ') || expiry || '');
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
    cell(row,price(s.quote?.price),s.market_error ? '[' + s.market_error + '] 无行情权限' : s.quote && new Date(s.quote.timestamp*1000).toLocaleTimeString());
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

const gateway=el('gateway'), screenArea=el('screen');
let desktop;
function gatewayStatus(message, retry=false) {
  set('vncStatus',message);
  el('vncStatus').hidden=!message;
  el('retry').hidden=!retry;
  screenArea.hidden=!!message;
}
async function connectGateway() {
  gatewayStatus('正在连接…');
  let socket;
  try {
    const {default:RFB}=await import('/novnc/core/rfb.js');
    if (!gateway.open || desktop) return;
    socket=new WebSocket(location.origin.replace(/^http/,'ws')+'/api/vnc');
    if (token) socket.addEventListener('open',()=>socket.send(token),{once:true});
    desktop=new RFB(screenArea,socket);
  } catch {
    socket?.close();
    gatewayStatus('无法启动 noVNC，请检查网络并使用 HTTPS 或本机地址访问。',true);
    return;
  }
  const client=desktop;
  client.scaleViewport=true;
  client.addEventListener('connect',()=>{
    if (desktop!==client) return;
    gatewayStatus('');
    client.focus();
  });
  client.addEventListener('disconnect',()=>{
    if (desktop!==client) return;
    desktop=null;
    gatewayStatus('连接已断开。',true);
  });
}
el('vnc').onclick=()=>{
  gateway.showModal();
  connectGateway();
};
el('retry').onclick=connectGateway;
el('disconnect').onclick=()=>gateway.close();
gateway.onclose=()=>{
  desktop?.disconnect();
  desktop=null;
};
refresh();
setInterval(refresh,3000);
