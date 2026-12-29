import { locale, t } from '../../i18n';
import { userName, type Channel, type ChatUser, type GroupState } from './types';

export function displayName(user: ChatUser, nickname?: string): string {
  if (user.gone && !user.username) return t().chat.goneUser;
  return nickname || userName(user);
}

function sameDay(a: Date, b: Date): boolean {
  return a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
}

/// A message's time: "14:05" today, else with the date.
export function timeText(ms: number): string {
  const d = new Date(ms);
  const time = d.toLocaleTimeString(locale(), { hour: '2-digit', minute: '2-digit' });
  const now = new Date();
  if (sameDay(d, now)) return time;
  const yesterday = new Date(now.getTime() - 86_400_000);
  if (sameDay(d, yesterday)) return `${t().chat.yesterday} ${time}`;
  return `${d.toLocaleDateString(locale())} ${time}`;
}

export function dayText(ms: number): string {
  const d = new Date(ms);
  const now = new Date();
  if (sameDay(d, now)) return t().chat.today;
  if (sameDay(d, new Date(now.getTime() - 86_400_000))) return t().chat.yesterday;
  return d.toLocaleDateString(locale(), { year: 'numeric', month: 'long', day: 'numeric', weekday: 'short' });
}

export function fullTime(ms: number): string {
  return new Date(ms).toLocaleString(locale());
}

export function roleColor(group: GroupState | undefined, roles: string[] | undefined): string | undefined {
  if (!group || !roles?.length) return undefined;
  const colored = group.roles.filter((r) => roles.includes(r.id) && r.color).sort((a, b) => b.position - a.position)[0];
  return colored ? `#${colored.color.toString(16).padStart(6, '0')}` : undefined;
}

export function inviteLink(code: string): string {
  return `${location.origin}${new URL(document.baseURI).pathname.replace(/\/$/, '')}/chat/invite/${code}`;
}

/// Channels in display order: outside any category first, then each
/// category followed by its channels.
export function orderChannels(channels: Channel[]): Channel[] {
  const by = (a: Channel, b: Channel) => a.position - b.position || (a.id < b.id ? -1 : 1);
  const top = channels.filter((c) => !c.parent_id && c.kind !== 'category').sort(by);
  const cats = channels.filter((c) => c.kind === 'category').sort(by);
  const out = [...top];
  for (const cat of cats) {
    out.push(cat, ...channels.filter((c) => c.parent_id === cat.id).sort(by));
  }
  // Channels whose category is not visible.
  for (const c of channels) if (!out.includes(c)) out.push(c);
  return out;
}
