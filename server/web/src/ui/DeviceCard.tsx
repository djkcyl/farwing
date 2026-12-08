// A device as a card: wallpaper, name, state and "watch in the browser".
import { useEffect, useState } from 'react';
import { useT } from '../i18n/react';
import { fetchBlob, wallpaperUrl } from '../lib/api';
import { ago, deviceIdText, displayName, platformText, shareSummary } from '../lib/format';
import { Link, navigate } from '../lib/router';
import type { Device } from '../lib/types';
import { viewBlocker } from '../lib/devices';
import { Icon } from './icons';
import { Button, Online } from './kit';

/// Wallpapers already loaded on this page, by URL. A wallpaper URL names one
/// version of the image, so an entry never goes stale; the browser keeps the
/// files themselves (the server marks them immutable).
const shots = new Map<string, Promise<string>>();
const MAX_SHOTS = 128;

function loadShot(url: string): Promise<string> {
  let shot = shots.get(url);
  if (!shot) {
    shot = fetchBlob(url).then((blob) => URL.createObjectURL(blob));
    shot.catch(() => shots.delete(url));
    shots.set(url, shot);
    if (shots.size > MAX_SHOTS) {
      const [oldest, gone] = shots.entries().next().value!;
      shots.delete(oldest);
      gone.then((objectUrl) => URL.revokeObjectURL(objectUrl)).catch(() => undefined);
    }
  }
  return shot;
}

/// A device's desktop (its wallpaper), or its system's mark: a browser
/// shows a globe, a computer without a wallpaper a screen. Cards take the
/// small image (360p), the device page the full one (1080p).
export function DeviceShot({
  device,
  className = 'device-shot',
  iconSize = 34,
  size = 'small',
}: {
  device?: Pick<Device, 'wallpaper_url' | 'platform'>;
  className?: string;
  iconSize?: number;
  size?: 'small' | 'full';
}) {
  const wallpaper = device?.wallpaper_url ? wallpaperUrl(device.wallpaper_url, size) : '';
  const [shown, setShown] = useState<{ wallpaper: string; url: string }>();
  useEffect(() => {
    if (!wallpaper) return;
    let alive = true;
    loadShot(wallpaper)
      .then((url) => alive && setShown({ wallpaper, url }))
      .catch(() => undefined);
    return () => {
      alive = false;
    };
  }, [wallpaper]);
  const url = shown?.wallpaper === wallpaper ? shown.url : undefined;
  return (
    <div className={className} style={url ? { backgroundImage: `url(${url})` } : undefined}>
      {!url && <Icon name={device?.platform === 'web' ? 'globe' : 'monitor'} size={iconSize} />}
    </div>
  );
}

export function DeviceCard({ device: d, shared }: { device: Device; shared?: boolean }) {
  const t = useT();
  const blocker = viewBlocker(d);
  const watching = d.participants.length;
  return (
    <article className="device-card">
      <Link to={`/devices/${d.device_id}`} className="device-link" aria-label={d.alias}>
        <DeviceShot device={d} />
        {watching > 0 && (
          <span className="badge device-watching">
            <Icon name="eye" size={12} /> {t.devices.watching(watching)}
          </span>
        )}
      </Link>
      <div className="device-info">
        <div className="row gap-sm">
          <Link to={`/devices/${d.device_id}`} className="device-name ellipsis">
            {d.alias}
          </Link>
          <span className="grow" />
          <Online online={d.status === 'online'} text={d.status === 'online' ? t.common.online : ago(d.last_seen_at)} />
        </div>
        <div className="small muted ellipsis">
          {platformText(d.platform)} {d.version} · <span className="mono">{deviceIdText(d.device_id)}</span>
        </div>
        {shared && d.owner && (
          <div className="small muted ellipsis">
            {t.devices.sharedBy(displayName(d.owner))} · {shareSummary(d.granted)}
          </div>
        )}
        <div className="row gap-sm device-actions">
          <Button
            size="sm"
            variant="primary"
            icon="play"
            disabled={!!blocker}
            title={blocker}
            onClick={() => navigate(`/view/${d.device_id}`)}
          >
            {t.devices.watch}
          </Button>
          {d.policy.camera && (!d.owner || d.granted.includes('camera')) && (
            <Button
              size="sm"
              variant="ghost"
              icon="webcam"
              disabled={!!blocker}
              title={blocker}
              onClick={() => navigate(`/camera/${d.device_id}`)}
            >
              {t.devices.camera}
            </Button>
          )}
          <Button size="sm" variant="ghost" onClick={() => navigate(`/devices/${d.device_id}`)}>
            {t.common.details}
          </Button>
        </div>
      </div>
    </article>
  );
}
