import Link from "next/link";
import Code from "../../Code";
import { ApiTable, Jump, Table, Note } from "../../Api";
import { compat, compatEvents } from "../reference";

export const metadata = { title: "Lua compatibility" };

export default function Compatibility() {
  const groups = [
    { id: "try", title: "Try a resource" },
    { id: "limits", title: "What won’t work" },
    { id: "manifest", title: "Manifest" },
    { id: "replace", title: "What to use instead" },
    { id: "compat-events", title: "Events" },
    ...compat,
  ];
  return (
    <>
      <div className="eyebrow">Scripting reference</div>
      <h1>Lua compatibility</h1>
      <p className="lead">
        Many existing Lua resources, with an <code>fxmanifest.lua</code> or{" "}
        <code>__resource.lua</code> manifest, run on FasterMP as they are, as
        long as they only use what FasterMP provides. Threads, events, commands,
        timers, saved values and web pages work. Calls that change the game
        directly don’t, and need a FasterMP equivalent.
      </p>
      <Jump groups={groups} />

      <h2 id="try">Try a resource</h2>
      <ol>
        <li>
          Put the folder in the server’s <code>resources</code> directory under
          its original name.
        </li>
        <li>
          In the server console run <code>refresh</code>, then{" "}
          <code>start name</code>.
        </li>
        <li>
          Read the console. If a server script uses something missing, one line
          lists all of it:
          <Code>{`[name] its server scripts use what sixm doesn't have: ...`}</Code>
        </li>
        <li>
          Join and press <kbd>F9</kbd>. Client scripts get a line of their own:
          <Code>{`[name] uses what sixm doesn't have: CreateVehicle, SetEntityCoords, ...`}</Code>
        </li>
      </ol>
      <p>
        No such lines? It may already work. Respect the script’s licence when
        you change it, and credit its author.
      </p>

      <h2 id="limits">What won’t work</h2>
      <Table
        head={["It needs", "Today"]}
        rows={[
          [
            "Functions exported by another resource, or a framework built on them",
            "Not possible",
          ],
          [
            "A database",
            <>
              Not possible. Small data can use{" "}
              <code key="c">SetResourceKvp</code>.
            </>,
          ],
          [
            <code key="c">PerformHttpRequest</code>,
            "Always fails, so webhooks don’t work",
          ],
          [
            "JavaScript or C# scripts",
            "Not run. Lua only, plus JavaScript inside web pages",
          ],
          ["Streamed models, clothes or maps", "Not loaded"],
          [
            <>
              Files from another resource (<code key="c">@other/file.lua</code>)
            </>,
            "Not loaded. Copy the file in",
          ],
          [
            <>
              A remote <code key="c">ui_page</code>
            </>,
            "Only pages inside the resource",
          ],
          ["Calling game functions by hash", "Not possible"],
        ]}
      />
      <p>
        Some answers are fixed: <code>GetPlayerEndpoint</code> is empty, number plates are empty and{" "}
        <code>GetConvar</code> gives back your default. <code>DrawText</code>{" "}
        draws nothing; use a notice, a panel or a page.
      </p>

      <h2 id="manifest">Manifest</h2>
      <p>
        Without a <code>resource.toml</code>, the loader reads{" "}
        <code>fxmanifest.lua</code>, then <code>__resource.lua</code>. These
        resources start automatically. Arbitrary metadata is accepted, but only
        the keys below have an effect. Singular keys also accept plural lists,
        such as <code>{`client_scripts {"a.lua", "b.lua"}`}</code>.
      </p>
      <Table
        head={["Key", "Effect", "Example"]}
        rows={[
          [
            <code key="k">description</code>,
            "First value, for display",
            <code key="e">description "Counter"</code>,
          ],
          [
            <code key="k">version</code>,
            "First value, for display",
            <code key="e">version "1"</code>,
          ],
          [
            <code key="k">shared_script</code>,
            "Loads on both sides, before side scripts",
            <code key="e">shared_script "common.lua"</code>,
          ],
          [
            <code key="k">server_script</code>,
            "Server only",
            <code key="e">server_script "server/*.lua"</code>,
          ],
          [
            <code key="k">client_script</code>,
            "Game only",
            <code key="e">client_script "client.lua"</code>,
          ],
          [
            <code key="k">file</code>,
            "A page asset when there is a page, otherwise readable client text",
            <code key="e">{`files {"ui/*.css"}`}</code>,
          ],
          [
            <code key="k">ui_page</code>,
            "The first entry; local HTML only",
            <code key="e">ui_page "ui/index.html"</code>,
          ],
          [
            <code key="k">export</code>,
            "A game-side function callable within this resource",
            <code key="e">export "count"</code>,
          ],
          [
            <code key="k">server_export</code>,
            "The server-side counterpart",
            <code key="e">server_export "count"</code>,
          ],
          [
            <code key="k">dependency</code>,
            "Diagnostic only",
            <code key="e">dependency "other"</code>,
          ],
        ]}
      />
      <p>
        Patterns use <code>*</code> within a name and <code>**</code> across
        folders. Up to 4096 files are scanned, 12 levels deep, skipping names
        that start with a dot, symbolic links and <code>node_modules</code>.
        Only <code>.lua</code> scripts run. Add a <code>resource.toml</code> and
        the folder loads as a native resource instead, even if the old manifest
        is still there.
      </p>

      <h2 id="replace">What to use instead</h2>
      <p>
        For calls with no compatible version, use the FasterMP call. A server
        script can also hand the work to a small native resource with{" "}
        <code>TriggerEvent</code>.
      </p>
      <Table
        head={["Instead of", "Use"]}
        rows={[
          [
            <code key="a">SetEntityCoords(PlayerPedId(), ...)</code>,
            <>
              <code key="b">teleport.to(x, y, z)</code> in the game
            </>,
          ],
          [
            <code key="a">CreateVehicle</code>,
            <>
              <code key="b">spawn_car(player, model)</code> on the server.
              Everyone sees it.
            </>,
          ],
          [
            <code key="a">DeleteEntity(vehicle)</code>,
            <>
              <code key="b">remove_object(car)</code> on the server
            </>,
          ],
          [
            <code key="a">SetPlayerModel</code>,
            <>
              <code key="b">skin.set(model)</code> in the game
            </>,
          ],
          [
            <code key="a">SetPlayerRoutingBucket</code>,
            <>
              <code key="b">set_zone(player, n)</code> on the server
            </>,
          ],
          [
            "Cancelling a weapon damage event",
            <>
              <code key="b">on("impact", ...)</code> returning false
            </>,
          ],
          [
            <code key="a">IsControlJustPressed</code>,
            <>
              <code key="b">input.pressed("e")</code>, or{" "}
              <code key="c">RegisterKeyMapping</code>
            </>,
          ],
          [
            <>
              <code key="a">DrawText</code>, <code key="c">AddTextEntry</code>
            </>,
            <>
              <code key="b">ui.show</code>, <code key="c">ui.notify</code> or a
              page
            </>,
          ],
          [
            <>
              <code key="a">SetEntityHealth</code>,{" "}
              <code key="b">NetworkResurrectLocalPlayer</code>
            </>,
            <>
              <code key="c">health.set</code>, <code key="d">health.revive</code>
            </>,
          ],
          [
            <>
              <code key="a">AddBlipForCoord</code>
            </>,
            <code key="b">map.marks</code>,
          ],
          [
            <>
              <code key="a">SetClockTime</code>, <code key="b">SetWeatherTypeNow</code>
            </>,
            <>
              <code key="c">world.set_time</code>,{" "}
              <code key="d">world.set_weather</code> on the server
            </>,
          ],
          [
            <code key="a">GiveWeaponToPed</code>,
            <>
              <code key="b">give_weapon</code> on the server, with the weapons
              resource running
            </>,
          ],
          [
            "Clothing, creating characters or props",
            "Not available yet",
          ],
        ]}
      />
      <p>
        Models differ too: hashes are 64-bit, so take them from the bundled car
        resource’s list. Saved coordinates from another map need replacing.
      </p>

      <h3>Converting to a native resource</h3>
      <Table
        head={["Compatibility", "Native"]}
        rows={[
          [
            <code key="a">fxmanifest.lua</code>,
            <code key="b">resource.toml</code>,
          ],
          [
            <code key="a">RegisterCommand(name, fn, true)</code>,
            <code key="b">{`register_command(name, fn, { restricted = true })`}</code>,
          ],
          [
            <code key="a">TriggerClientEvent(name, player, ...)</code>,
            <code key="b">net.emit(player, name, ...)</code>,
          ],
          [
            <code key="a">TriggerServerEvent(name, ...)</code>,
            <code key="b">net.emit(name, ...)</code>,
          ],
          [
            <code key="a">RegisterNetEvent(name, fn)</code>,
            <>
              <code key="b">net.on(name, fn)</code>; the server handler’s first
              argument is the player
            </>,
          ],
          [
            <>
              <code key="a">AddEventHandler</code> /{" "}
              <code key="c">TriggerEvent</code>
            </>,
            <>
              <code key="b">on</code> / <code key="c">emit</code>
            </>,
          ],
          [
            <code key="a">CreateThread</code>,
            <>
              <code key="b">set_interval(ms, fn)</code>, or{" "}
              <code key="c">on("tick", fn)</code> for every frame
            </>,
          ],
          [
            <code key="a">SetResourceKvp</code>,
            <>
              <code key="b">store.set</code>, which also saves tables
            </>,
          ],
          [
            <>
              <code key="a">playerJoining</code> /{" "}
              <code key="c">playerDropped</code>
            </>,
            <>
              <code key="b">player_joined</code> /{" "}
              <code key="c">player_left</code>
            </>,
          ],
          [
            <code key="a">GetEntityCoords(GetPlayerPed(id))</code>,
            <code key="b">player(id).pos</code>,
          ],
        ]}
      />

      <h2 id="compat-events">Events</h2>
      <p>
        Listen with <code>AddEventHandler</code>. Start events fire in the order
        below and are notifications, not permission checks. To cancel hits, use
        a native server handler for <code>impact</code>.
      </p>
      <Table
        head={["Event", "Arguments", "When"]}
        rows={compatEvents.map(([n, a, d]) => [<code key="n">{n}</code>, a, d])}
      />

      <h2>Globals</h2>
      <p>
        <code>source</code> is the current caller: the sending player on the
        server, 65535 for server events in the game, and 0 or an empty string
        outside an event. <code>_G</code> is the resource’s environment and{" "}
        <code>json.null</code> is the encoder’s null. Examples use{" "}
        <code>res = GetCurrentResourceName()</code>.
      </p>
      <Code>{`local res = GetCurrentResourceName()
RegisterNetEvent("demo:ping", function(n)
    print("ping from", source, n)
    TriggerClientEvent("demo:pong", source, n + 1)
end)`}</Code>

      {compat.map((group) => (
        <ApiTable group={group} key={group.id} />
      ))}

      <Note>
        Done porting? Test with two players and <code>restart</code> the
        resource while people are connected. See the{" "}
        <Link href="/docs/scripting/networking#checklist">checklist</Link>.
      </Note>
    </>
  );
}
