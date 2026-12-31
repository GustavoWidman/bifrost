# three machines on one network: the gate, with a proxy on 443 and the keeper
# behind it, a laptop with its firewall up, and a visitor from the internet.
# eth1 stands in for tailscale0 with the 100.64 addresses the gate and the laptop
# have on it, and a fake tailscaled on the gate knows the laptop and nobody else.
{ self, upstreamer }:
let
  zone = "preview.test";
  tailnetZone = "tail.preview.test";
  public = "192.168.1.1";
  gate = "100.64.0.1";
  laptop = "100.64.0.2";
  on = address: {
    inherit address;
    prefixLength = if address == public then 24 else 10;
  };
  names = [
    "plantao"
    "docs"
    "nothing"
    "bifrost"
  ];
in
{
  name = "bifrost";

  nodes.gate =
    { pkgs, ... }:
    let
      certificate = pkgs.runCommand "certificate" { nativeBuildInputs = [ pkgs.openssl ]; } ''
        mkdir $out
        openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 36500 \
          -subj "/CN=*.${zone}" -addext "subjectAltName=DNS:*.${zone},DNS:*.${tailnetZone}" \
          -keyout $out/key.pem -out $out/cert.pem
      '';
    in
    {
      imports = [
        self.nixosModules.default
        upstreamer.nixosModules.default
      ];

      networking.interfaces.eth1.ipv4.addresses = pkgs.lib.mkForce [
        (on public)
        (on gate)
      ];
      services.tailscale.interfaceName = "eth1";

      services.bifrostd = {
        enable = true;
        inherit zone tailnetZone;
        address = gate;
        allow = [ "tag:fleet" ];
      };

      services.upstreamer = {
        enable = true;
        virtualHosts = pkgs.lib.genAttrs [ "*.${zone}" "*.${tailnetZone}" ] (_: {
          tls = {
            certFile = "/etc/preview/cert.pem";
            keyFile = "/etc/preview/key.pem";
          };
          routes = [ { proxy.to = "http://127.0.0.1:45734"; } ];
        });
      };
      environment.etc."preview/cert.pem" = {
        source = "${certificate}/cert.pem";
        mode = "0444";
      };
      environment.etc."preview/key.pem" = {
        source = "${certificate}/key.pem";
        mode = "0444";
      };

      systemd.services.tailscaled-fake = {
        requiredBy = [ "bifrostd.service" ];
        before = [ "bifrostd.service" ];
        serviceConfig = {
          RuntimeDirectory = "tailscale";
          # anyone may ask tailscaled
          UMask = "0000";
          ExecStart = "${pkgs.python3}/bin/python3 ${pkgs.writeText "tailscaled.py" ''
            import http.server
            import json
            import socketserver
            import urllib.parse

            LAPTOP = {
                "Node": {"Name": "laptop.tail0000.ts.net.", "Tags": ["tag:fleet"]},
                "UserProfile": {"LoginName": "tagged-devices"},
            }

            class Whois(http.server.BaseHTTPRequestHandler):
                def do_GET(self):
                    query = urllib.parse.parse_qs(urllib.parse.urlsplit(self.path).query)
                    known = query.get("addr", [""])[0].split(":")[0] == "${laptop}"
                    self.send_response(200 if known else 404)
                    self.end_headers()
                    self.wfile.write(json.dumps(LAPTOP).encode() if known else b"")

                def address_string(self):
                    return "local"

            path = "/run/tailscale/tailscaled.sock"
            socketserver.ThreadingUnixStreamServer(path, Whois).serve_forever()
          ''}";
        };
      };
    };

  nodes.laptop =
    { pkgs, ... }:
    {
      imports = [ self.nixosModules.default ];

      networking.interfaces.eth1.ipv4.addresses = pkgs.lib.mkForce [ (on laptop) ];
      networking.hosts.${gate} = [ "docs.${tailnetZone}" ];
      environment.systemPackages = [
        pkgs.curl
        pkgs.python3
      ];
      services.tailscale.interfaceName = "eth1";

      programs.bifrost = {
        enable = true;
        url = "http://${gate}:45733";
      };

      # as dev servers do, it listens on localhost and nowhere else
      systemd.services.plantao = {
        wantedBy = [ "multi-user.target" ];
        serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 -m http.server --bind 127.0.0.1 --directory ${pkgs.writeTextDir "index.html" "on call: nobody"} 4317";
      };
    };

  nodes.visitor =
    { pkgs, ... }:
    {
      # a stranger on the tailnet as well, to knock on the relay and the keeper
      networking.interfaces.eth1.ipv4.addresses = [ (on "100.64.0.3") ];
      networking.hosts.${public} = map (name: "${name}.${zone}") names;
      environment.systemPackages = [ pkgs.curl ];
    };

  testScript = ''
    from datetime import timedelta

    # the brackets keep the pattern from finding the shell that runs it
    RELAYS = "pgrep -f '[b]ifrost relay'"

    def status(name, *options):
        return visitor.succeed(
            f"curl -ks -o /dev/null -w '%{{http_code}}' {' '.join(options)} https://{name}.${zone}/"
        )

    start_all()
    gate.wait_for_unit("bifrostd.service")
    gate.wait_for_open_port(45733, "${gate}")
    gate.wait_for_unit("upstreamer.service")
    laptop.wait_for_open_port(4317, "127.0.0.1")
    visitor.wait_for_unit("multi-user.target")

    with subtest("the bridge stands, and leads nowhere yet"):
        assert status("bifrost") == "200"
        assert status("plantao") == "404"

    with subtest("a port of localhost becomes public"):
        url = laptop.succeed("bifrost open 4317 --name plantao 2>/dev/null").strip()
        assert url == "https://plantao.${zone}", url
        assert "on call: nobody" in visitor.succeed(f"curl -ks {url}/")

    with subtest("only the keeper crosses the relay, and strangers don't reach the keeper"):
        relay = laptop.succeed("ss -Hltn | grep -oE '${laptop}:457[4-9][0-9]|${laptop}:458[0-3][0-9]'").strip()
        visitor.fail(f"curl -s --max-time 5 http://{relay}/")
        visitor.fail("curl -sf --max-time 5 http://${gate}:45733/api/bridges")

    with subtest("a restarted keeper still has its bridges"):
        gate.systemctl("restart bifrostd.service")
        gate.wait_for_open_port(45733, "${gate}")
        visitor.wait_until_succeeds("curl -ksf https://plantao.${zone}/", timeout=timedelta(seconds=30))

    with subtest("a password is asked for"):
        said = laptop.succeed("bifrost open 4317 --name docs --password 2>&1 >/dev/null")
        password = said.split("password ")[1].split(",")[0].split()[0]
        assert status("docs") == "401"
        assert status("docs", f"-u bifrost:{password}") == "200"
        assert "who goes there?" in visitor.succeed("curl -ks -H 'Accept: text/html' https://docs.${zone}/")
        link = f"https://docs.${zone}/.bifrost/{password}/"
        assert link.rstrip("/") in said, said
        assert "on call: nobody" in visitor.succeed(f"curl -ksL -c /tmp/jar -b /tmp/jar {link}")

    with subtest("a bridge for the tailnet is no bridge to anybody else"):
        url = laptop.succeed("bifrost open 4317 --name docs --tailscale 2>/dev/null").strip()
        assert url == "https://docs.${tailnetZone}", url
        laptop.succeed(f"curl -ks -u bifrost:{password} {url}/ | grep 'on call: nobody'")
        answer = "curl -ksi https://{}.${zone}/ | grep -vi '^date:'"
        assert visitor.succeed(answer.format("docs")) == visitor.succeed(answer.format("nothing"))

    with subtest("closed is closed"):
        laptop.succeed(RELAYS)
        laptop.succeed("bifrost close plantao docs")
        assert status("plantao") == "404"
        assert status("docs") == "404"
        laptop.wait_until_fails(RELAYS, timeout=timedelta(seconds=15))

    with subtest("a folder becomes public without a service"):
        laptop.succeed("mkdir /root/site && echo 'nobody serves this' > /root/site/index.html")
        laptop.succeed("bifrost open /root/site --name docs")
        assert "nobody serves this" in visitor.succeed("curl -ksf https://docs.${zone}/")
        laptop.succeed("bifrost close docs")

    with subtest("a service of bifrost's own comes back when it dies and goes with its bridge"):
        laptop.succeed("bifrost open 4318 --name docs -- python3 -m http.server --directory /root/site 4318")
        assert "nobody serves this" in visitor.succeed("curl -ksf https://docs.${zone}/")
        laptop.succeed("pkill -KILL -f '[h]ttp.server --directory /root/site'")
        visitor.wait_until_succeeds("curl -ksf https://docs.${zone}/", timeout=timedelta(seconds=30))
        laptop.succeed("bifrost close docs")
        laptop.fail("pgrep -f '[h]ttp.server --directory /root/site'")
        laptop.fail("pgrep -f '[b]ifrost watcher'")

    with subtest("a lease runs out by itself"):
        laptop.succeed("bifrost open 4317 --name plantao --for 3s")
        visitor.wait_until_succeeds(
            "test $(curl -ks -o /dev/null -w '%{http_code}' https://plantao.${zone}/) = 404", timeout=timedelta(seconds=30)
        )
  '';
}
