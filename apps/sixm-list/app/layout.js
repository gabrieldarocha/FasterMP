import "@fontsource-variable/inter/index.css";
import "@fontsource/barlow-condensed/latin-700-italic.css";
import "./style.css";
import "./site.css";
import { Header, Brand } from "./Navigation";
import Link from "next/link";

export const metadata = {
  title: {
    default: "FasterMP — Community multiplayer",
    template: "%s · FasterMP",
  },
  description:
    "Play together on community servers, host a private session or build your own game modes with FasterMP.",
};

export default function Layout({ children }) {
  return (
    <html lang="en">
      <body>
        <Header />
        {children}
        <div className="end">
          <div className="wrap">
            <Brand />
            <Link href="/servers">Servers</Link>
            <Link href="/docs">Documentation</Link>
            <Link href="/docs/troubleshooting">Support</Link>
            <a href="https://fluxer.gg/5G405E0X" rel="noopener">
              Community
            </a>
            <a href="https://github.com/traidy2222/FasterMP" rel="noopener">
              Source code
            </a>
          </div>
        </div>
      </body>
    </html>
  );
}
