// Command catalog checks the live /plugin choices with an operator and a member.
package main

import (
	"context"
	"fmt"
	"log/slog"
	"net"
	"os"
	"strconv"
	"time"

	"sculith-interop/internal/loginprofile"

	"github.com/df-mc/go-nethernet"
	"github.com/google/uuid"
	"github.com/pion/webrtc/v4"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

const (
	file   = "\"Probe File.wasm\""
	plugin = "sculith-wasm-audio-probe"
)

var verbs = map[string]string{"SculithPluginFiles": "load", "SculithActivePlugins": "unload"}

// The catalog carries empty definitions. Check the argument bindings by index,
// since the server can reorder unrelated enums when rebuilding the catalog.
func catalog(p *packet.AvailableCommands) (bool, error) {
	slots := map[string]uint32{}
	for i, entry := range p.DynamicEnums {
		verb, ok := verbs[entry.Type]
		if !ok {
			continue
		}
		if _, found := slots[verb]; found || len(entry.Values) != 0 {
			return false, fmt.Errorf("duplicate or populated initial enum %s", verb)
		}
		slots[verb] = uint32(i)
	}
	visible := false
	for _, cmd := range p.Commands {
		if cmd.Name != "plugin" {
			continue
		}
		if visible || len(slots) != len(verbs) {
			return false, fmt.Errorf("duplicate /plugin or missing dynamic enums")
		}
		visible = true
		for _, overload := range cmd.Overloads {
			a := overload.Parameters
			if len(a) != 2 {
				continue
			}
			verb := a[0].Name
			if verb != "load" && verb != "unload" {
				continue
			}
			const literal = protocol.CommandArgValid | protocol.CommandArgEnum
			index := a[0].Type &^ literal
			if a[0].Type&literal != literal || index >= uint32(len(p.Enums)) {
				return false, fmt.Errorf("invalid literal for /plugin %s", verb)
			}
			values := p.Enums[index].ValueIndices
			if len(values) != 1 || values[0] >= uint32(len(p.EnumValues)) || p.EnumValues[values[0]] != verb {
				return false, fmt.Errorf("wrong literal for /plugin %s", verb)
			}
			slot, ok := slots[verb]
			if !ok || a[1].Type != protocol.CommandArgValid|protocol.CommandArgSoftEnum|slot {
				return false, fmt.Errorf("duplicate binding or wrong enum for /plugin %s", verb)
			}
			delete(slots, verb)
		}
	}
	if len(slots) != 0 {
		return false, fmt.Errorf("unbound plugin enums: %v", slots)
	}
	return visible, nil
}

func send(c *minecraft.Conn, line string) error {
	if err := c.WritePacket(&packet.CommandRequest{
		CommandLine:   line,
		CommandOrigin: protocol.CommandOrigin{Origin: protocol.CommandOriginPlayer, UUID: uuid.New()},
	}); err != nil {
		return err
	}
	return c.Flush()
}

func inspect(c *minecraft.Conn, actor bool) error {
	var member, op, initial, enabled, ready bool
	phase := "initial"
	latencyReplies := 0
	updates := map[string]string{}
	for {
		pk, err := c.ReadPacket()
		if err != nil {
			return fmt.Errorf("%s: %w", phase, err)
		}
		switch p := pk.(type) {
		case *packet.NetworkStackLatency:
			// An observer sends no commands. Keep both players connected while
			// the other edition joins or the server compiles a new component.
			if !p.NeedsResponse {
				continue
			}
			if err := c.WritePacket(&packet.NetworkStackLatency{Timestamp: p.Timestamp}); err != nil {
				return fmt.Errorf("%s latency reply: %w", phase, err)
			}
			if err := c.Flush(); err != nil {
				return fmt.Errorf("%s latency flush: %w", phase, err)
			}
			latencyReplies++
			continue
		case *packet.UpdateAbilities:
			data := p.AbilityData
			if data.EntityUniqueID != c.GameData().EntityUniqueID {
				continue
			}
			member = data.PlayerPermissions == 1 && data.CommandPermissions == 0
			op = data.PlayerPermissions == 2 && data.CommandPermissions == 1
			if op && (!actor || phase == "revoked") {
				return fmt.Errorf("unexpected operator permissions")
			}
		case *packet.AvailableCommands:
			visible, err := catalog(p)
			if err != nil {
				return err
			}
			if visible && (!actor || phase == "initial" || phase == "revoked") {
				return fmt.Errorf("non-operator received plugin catalog")
			}
			if len(updates) != 0 || (enabled && !visible && phase != "cleared") {
				return fmt.Errorf("incomplete enum pair or missing clears during %s", phase)
			}
			initial, enabled, ready = true, visible, false
		case *packet.UpdateSoftEnum:
			verb, ok := verbs[p.EnumType]
			if !ok {
				continue
			}
			if !actor || !enabled || phase == "revoked" {
				return fmt.Errorf("unexpected %s update for member", verb)
			}
			_, duplicate := updates[verb]
			if duplicate || p.ActionType != packet.SoftEnumActionSet || len(p.Options) > 1 ||
				(len(p.Options) == 1 && p.Options[0] == "") {
				return fmt.Errorf("unexpected %s options during %s: %q", verb, phase, p.Options)
			}
			updates[verb] = ""
			if len(p.Options) == 1 {
				updates[verb] = p.Options[0]
			}
			// Judge each complete pair immediately. A single packet during unload
			// can legitimately precede the clear of the old active name.
			if len(updates) != len(verbs) {
				continue
			}
			files, active := updates["load"], updates["unload"]
			clear(updates)
			ready = true
			fmt.Printf("BEDROCK_CHOICES phase=%s load=%q unload=%q\n", phase, files, active)
			switch {
			case files == file && active == "" && phase == "operator":
				phase = "loading"
				if err := send(c, "/plugin load "+files); err != nil {
					return err
				}
			case files == "" && active == plugin && phase == "loading":
				phase = "unloading"
				if err := send(c, "/plugin unload "+active); err != nil {
					return err
				}
			case files == file && active == "" && phase == "unloading":
				phase = "unloaded"
				fmt.Println("BEDROCK_UNLOADED")
			case files == "" && active == "" && phase == "unloaded":
				phase = "cleared"
			case files == "" && active == "" && (phase == "member" || phase == "operator" || phase == "cleared"):
			case files == file && active == "" && (phase == "loading" || phase == "unloaded"):
			case files == "" && active == plugin && phase == "unloading":
			default:
				return fmt.Errorf("wrong options during %s: files=%q active=%q", phase, files, active)
			}
		case *packet.SetPlayerGameType:
			if p.GameType != packet.GameTypeCreative {
				continue
			}
			if !member || enabled || (actor && phase != "revoked") || (!actor && phase != "member") {
				return fmt.Errorf("invalid final state for %s", phase)
			}
			fmt.Printf("BEDROCK_LATENCY_REPLIES %d\n", latencyReplies)
			fmt.Printf("BEDROCK_DONE protocol=%d actor=%t\n", protocol.CurrentProtocol, actor)
			return nil
		}
		switch {
		case phase == "initial" && initial && !enabled && member:
			phase = "member"
			fmt.Printf("BEDROCK_READY protocol=%d actor=%t\n", protocol.CurrentProtocol, actor)
		case phase == "member" && actor && enabled && op && ready:
			phase = "operator"
			fmt.Println("BEDROCK_GRANTED")
		case phase == "cleared" && member && !enabled:
			phase = "revoked"
			fmt.Println("BEDROCK_REVOKED")
		}
	}
}

func run() error {
	if len(os.Args) != 3 || (os.Args[2] != "actor" && os.Args[2] != "member") {
		return fmt.Errorf("usage: catalog PORT actor|member")
	}
	port, err := strconv.ParseUint(os.Args[1], 10, 16)
	if err != nil || port == 0 {
		return fmt.Errorf("invalid loopback port")
	}
	var settings webrtc.SettingEngine
	settings.SetIncludeLoopbackCandidate(true)
	settings.SetNetworkTypes([]webrtc.NetworkType{webrtc.NetworkTypeUDP4})
	settings.SetIPFilter(func(ip net.IP) bool { return ip.IsLoopback() })
	api := webrtc.NewAPI(webrtc.WithSettingEngine(settings))
	minecraft.RegisterNetwork("plugin-loopback", func(log *slog.Logger) minecraft.Network {
		return minecraft.NetherNet{Log: log, Dialer: nethernet.Dialer{API: api}}
	})
	actor := os.Args[2] == "actor"
	d := minecraft.Dialer{}
	d.IdentityData.DisplayName = "PlugMember"
	if actor {
		d.IdentityData.DisplayName = "PlugActor"
	}
	d.IdentityData.Identity = uuid.NewString()
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	c, err := loginprofile.DialContext(ctx, d, "plugin-loopback", fmt.Sprintf("http://127.0.0.1:%d", port))
	if err != nil {
		return err
	}
	defer c.Close()
	if err = c.DoSpawnContext(ctx); err != nil {
		return err
	}
	if err = c.SetReadDeadline(time.Now().Add(130 * time.Second)); err != nil {
		return err
	}
	return inspect(c, actor)
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
