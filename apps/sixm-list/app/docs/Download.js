import { Download as Icon } from "lucide-react";
export default function Download({ server = false }) {
  const file = server ? "sixm-server-p11.zip" : "sixm-mod-p11.zip";
  return (
    <a
      className="action"
      href={
        "https://github.com/traidy2222/FasterMP/releases/latest/download/" + file
      }
    >
      <Icon />
      Download {server ? "server" : "client"} · p11
    </a>
  );
}
