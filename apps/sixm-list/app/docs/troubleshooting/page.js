import Link from "next/link";
import Code from "../Code";
export const metadata = { title: "Troubleshooting" };
export default function Support() {
  return (
    <>
      <h1>Troubleshooting</h1>
      <p>
        Start with the symptom you see. For connection errors, keep the exact
        refusal message handy so your host can check it against the server
        console.
      </p>
      <h2>The browser won’t open in game</h2>
      <p>
        Check the profile’s bindings. Try <kbd>F8</kbd> or <kbd>Home</kbd>. Open
        the console with <kbd>F9</kbd> or <kbd>F8</kbd> and run the command
        below. A build number confirms that the client loaded.
      </p>
      <Code>update</Code>
      <p>
        If you get no response, close the game and check that both files are
        directly in the active mods directory. Follow the{" "}
        <Link href="/docs">installation guide</Link> to remove duplicates.
      </p>
      <h2>Join does nothing</h2>
      <p>
        Leave the game running. Copy the command beside Join in the directory,
        paste it into the game console and press Enter. See the{" "}
        <Link href="/docs">one-click setup</Link> to register links.
      </p>
      <h2>The list is empty</h2>
      <p>
        Choose All servers, clear your search and reset filters. Friends-only
        servers require an invitation. Public hosts can run <code>who</code> in
        their server console to check listing status. A console line saying
        the server is <code>not accepted on this list</code> means the list’s
        maintainers blocked it; players can still join it by address.
      </p>
      <h2>Versions don’t match</h2>
      <p>
        The client and server must use the same protocol. Check the version in
        the directory and ask the host which build they run. Update the older
        side and restart before trying again.
      </p>
      <h2>Friends outside my network time out</h2>
      <p>
        Test a local connection first. Check the result of <code>who</code> on
        the host. Confirm that the intended network profile allows the
        configured UDP port, normally <code>30120</code>. An address that works
        on your home network may be unreachable elsewhere.
      </p>
      <h2>The certificate changed</h2>
      <p>
        Stop and confirm the new fingerprint directly with the host before
        reconnecting. If you host the server, check that you started it from the
        folder containing your original key and certificate.
      </p>
      <Link href="/servers">Return to the directory →</Link>
    </>
  );
}
