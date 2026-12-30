import { DEVELOPMENT_APP } from './buildFlavor';

// This link only wakes the inbox. It carries no path, chat content, or upload authorization.
export function isWechatShareLink(url: string): boolean {
  const link = `${DEVELOPMENT_APP ? 'devify-dev' : 'devify'}://wechat-share`;
  return url === link || url === `${link}/`;
}
