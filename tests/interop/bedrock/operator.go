package main

import (
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"os"
	"slices"
	"strings"
	"time"

	"github.com/google/uuid"
	"github.com/sandertv/gophertunnel/minecraft"
	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

// Bedrock sends action forms with typed elements. The plugin API's buttons
// array is converted by CModalFormRequest::encode_plugin_form on the server.
func introResponse(data []byte, stage int) ([]byte, error) {
	pages := []int{1, 2, 1, 3}
	choices := []string{"2", "0", "0", "1"}
	var definition struct {
		Type     string
		Title    string
		Elements []struct{ Type, Text string }
	}
	if err := json.Unmarshal(data, &definition); err != nil {
		return nil, err
	}
	if stage < 0 || stage >= len(pages) || definition.Type != "form" || len(definition.Elements) != 3 ||
		!strings.Contains(definition.Title, fmt.Sprintf("%d/3", pages[stage])) {
		return nil, fmt.Errorf("unexpected intro %q type=%q elements=%d stage=%d",
			definition.Title, definition.Type, len(definition.Elements), stage)
	}
	for index, label := range []string{"이전", "닫기", "다음"} {
		button := definition.Elements[index]
		if button.Type != "button" || !strings.Contains(button.Text, label) {
			return nil, fmt.Errorf("unexpected intro button %d on %q", index, definition.Title)
		}
	}
	return []byte(choices[stage]), nil
}

// Check the decoded packet. Table offsets and overload order can change when
// the server rebuilds the catalog, so compare command names and arities.
func commandCatalog(p *packet.AvailableCommands) (string, error) {
	for _, enum := range p.Enums {
		for _, index := range enum.ValueIndices {
			if index >= uint32(len(p.EnumValues)) {
				return "", fmt.Errorf("missing value %d in command enum %q", index, enum.Type)
			}
		}
	}
	signature := make(map[string][]int, len(p.Commands))
	for _, cmd := range p.Commands {
		if _, exists := signature[cmd.Name]; exists || cmd.Name == "" {
			return "", fmt.Errorf("duplicate or empty command name %q", cmd.Name)
		}
		if cmd.AliasesOffset != ^uint32(0) && cmd.AliasesOffset >= uint32(len(p.Enums)) {
			return "", fmt.Errorf("invalid aliases for %q", cmd.Name)
		}
		for _, index := range cmd.ChainedSubcommandOffsets {
			if index >= uint32(len(p.ChainedSubcommands)) {
				return "", fmt.Errorf("invalid chained command for %q", cmd.Name)
			}
		}
		arity := make([]int, 0, len(cmd.Overloads))
		for _, overload := range cmd.Overloads {
			arity = append(arity, len(overload.Parameters))
			optional := false
			for _, param := range overload.Parameters {
				if optional && !param.Optional {
					return "", fmt.Errorf("required parameter %s after optional argument in %s", param.Name, cmd.Name)
				}
				optional = param.Optional
				index := param.Type & (protocol.CommandArgValid - 1)
				var size int
				switch {
				case param.Type&protocol.CommandArgEnum != 0:
					size = len(p.Enums)
				case param.Type&protocol.CommandArgSoftEnum != 0:
					size = len(p.DynamicEnums)
				case param.Type&protocol.CommandArgSuffixed != 0:
					size = len(p.Suffixes)
				case param.Type&protocol.CommandArgTypeChainedCommand != 0:
					size = len(p.ChainedSubcommands)
				default:
					continue
				}
				if index >= uint32(size) {
					return "", fmt.Errorf("invalid index %d for %s %s, table size %d", index, cmd.Name, param.Name, size)
				}
			}
		}
		if cmd.Name == "execute" {
			if err := checkExecute(p, cmd); err != nil {
				return "", err
			}
		}
		slices.Sort(arity)
		signature[cmd.Name] = arity
	}
	data, err := json.Marshal(signature)
	if err != nil {
		return "", err
	}
	return fmt.Sprintf("%x", sha256.Sum256(data)), nil
}

// A chained argument names a table, whose edges bind each literal to its
// enum. In-range indices alone do not prove that "as" can continue to "run".
func checkExecute(p *packet.AvailableCommands, cmd protocol.Command) error {
	for _, offset := range cmd.ChainedSubcommandOffsets {
		table := p.ChainedSubcommands[offset]
		literals := make(map[string]uint32, len(table.Values))
		for _, pair := range table.Values {
			if pair.Index >= uint32(len(p.ChainedSubcommandValues)) || pair.Value >= uint32(len(p.Enums)) {
				return fmt.Errorf("invalid execute chain entry %d:%d", pair.Index, pair.Value)
			}
			literals[p.ChainedSubcommandValues[pair.Index]] = pair.Value
		}
		connected := map[string]bool{}
		for _, overload := range cmd.Overloads {
			args := overload.Parameters
			if !overload.Chaining || len(args) < 2 || args[0].Name != "subcommand" || args[0].Type&protocol.CommandArgEnum == 0 {
				continue
			}
			index := args[0].Type & (protocol.CommandArgValid - 1)
			last := args[len(args)-1]
			for _, value := range p.Enums[index].ValueIndices {
				name := p.EnumValues[value]
				if id, ok := literals[name]; !ok || id != index || last.Optional {
					continue
				}
				switch name {
				case "as", "summon":
					if len(args) == 3 && last.Type == protocol.CommandArgValid|protocol.CommandArgTypeChainedCommand|offset &&
						last.Options&protocol.ParamOptionAsChainedCommand != 0 {
						connected[name] = true
					}
				case "run":
					// BDS advertises Command as 0x5a on 2225 and 2259. The Go enum still uses 0x57.
					if len(args) == 2 && last.Type == protocol.CommandArgValid|0x5a &&
						last.Options&protocol.ParamOptionHasSemanticConstraint != 0 {
						connected[name] = true
					}
				}
			}
		}
		if connected["as"] && connected["summon"] && connected["run"] {
			return nil
		}
	}
	return fmt.Errorf("incomplete execute chain from as and summon to run")
}

// commandCatalog has already checked the indices. Inspect the argument's own
// enum, since unrelated commands share the global string table. Free-text
// overloads may coexist with the completion overload.
func registryChoices(p *packet.AvailableCommands, name string, position int) map[string]bool {
	choices := make(map[string]bool)
	for _, cmd := range p.Commands {
		if cmd.Name != name {
			continue
		}
		for _, overload := range cmd.Overloads {
			args := overload.Parameters
			if len(args) <= position {
				continue
			}
			if name == "execute" {
				first := args[0].Type
				if first&protocol.CommandArgEnum == 0 {
					continue
				}
				literal := p.Enums[first&(protocol.CommandArgValid-1)].ValueIndices
				if len(literal) != 1 || p.EnumValues[literal[0]] != "summon" {
					continue
				}
			}
			t := args[position].Type
			index := t & (protocol.CommandArgValid - 1)
			switch {
			case t&protocol.CommandArgEnum != 0:
				for _, i := range p.Enums[index].ValueIndices {
					choices[p.EnumValues[i]] = true
				}
			case t&protocol.CommandArgSoftEnum != 0:
				for _, value := range p.DynamicEnums[index].Values {
					choices[value] = true
				}
			}
		}
	}
	return choices
}

func checkRegistryChoices(p *packet.AvailableCommands, manifest string) error {
	var expected struct{ Items, Blocks, Entities, Biomes []string }
	if err := json.Unmarshal([]byte(manifest), &expected); err != nil {
		return err
	}
	for _, check := range []struct {
		command  string
		position int
		names    []string
	}{
		{"give", 1, expected.Items}, {"setblock", 1, expected.Blocks}, {"fillbiome", 2, expected.Biomes},
		{"summon", 0, expected.Entities}, {"execute", 1, expected.Entities},
	} {
		choices := registryChoices(p, check.command, check.position)
		for _, name := range check.names {
			if !choices[name] || !choices["minecraft:"+name] {
				return fmt.Errorf("missing short or namespaced completion %q for /%s argument %d", name, check.command, check.position+1)
			}
		}
	}
	fmt.Printf("OP_CHOICES items=%d blocks=%d entities=%d biomes=%d\n", len(expected.Items), len(expected.Blocks), len(expected.Entities), len(expected.Biomes))
	return nil
}

func observeOperator(c *minecraft.Conn, phase string) error {
	first := phase == "--op-first"
	restart := phase == "--op-restart"
	revoked := phase == "--op-revoked"
	want := byte(packet.PermissionLevelOperator)
	if first || revoked {
		want = packet.PermissionLevelMember
	}
	// A later UpdateAbilities packet can mask an incorrect StartGame value.
	if got := c.GameData().PlayerPermissions; got != want {
		return fmt.Errorf("%s StartGame permissions=%d, want %d", phase, got, want)
	}
	fmt.Printf("OP_START protocol=%d phase=%s permission=%d\n", protocol.CurrentProtocol, phase, want)
	c.SetReadDeadline(time.Now().Add(35 * time.Second))
	if err := c.WritePacket(&packet.ServerBoundLoadingScreen{Type: packet.LoadingScreenTypeEnd}); err != nil {
		return err
	}
	if err := c.Flush(); err != nil {
		return err
	}
	forms := 0
	var lastForm uint32
	member := want == packet.PermissionLevelMember
	var requested, operator, commands, catalog, sent, creative bool
	for {
		incoming, err := c.ReadPacket()
		if err != nil {
			return fmt.Errorf("%s forms=%d operator=%t member=%t gamemode=%t creative=%t: %w",
				phase, forms, operator, member, commands, creative, err)
		}
		switch p := incoming.(type) {
		case *packet.ModalFormRequest:
			if !first || p.FormID < 1<<31 || p.FormID <= lastForm {
				return fmt.Errorf("unexpected intro on %s, id=%d", phase, p.FormID)
			}
			response, err := introResponse(p.FormData, forms)
			if err != nil {
				return err
			}
			if err := c.WritePacket(&packet.ModalFormResponse{
				FormID: p.FormID, ResponseData: protocol.Option(response),
			}); err != nil {
				return err
			}
			if err := c.Flush(); err != nil {
				return err
			}
			forms++
			lastForm = p.FormID
		case *packet.UpdateAbilities:
			data := p.AbilityData
			if data.EntityUniqueID != c.GameData().EntityUniqueID {
				continue
			}
			for _, layer := range data.Layers {
				if layer.Type != protocol.AbilityLayerTypeBase {
					continue
				}
				flags := uint32(protocol.AbilityOperatorCommands | protocol.AbilityTeleport)
				operator = data.PlayerPermissions == 2 && data.CommandPermissions == 1 && layer.Values&flags == flags
				member = data.PlayerPermissions == 1 && data.CommandPermissions == 0 && layer.Values&flags == 0
				if revoked && operator {
					return fmt.Errorf("operator abilities returned after deop")
				}
				if !operator && !member {
					return fmt.Errorf("unexpected player/command permissions %d/%d with flags %x",
						data.PlayerPermissions, data.CommandPermissions, layer.Values)
				}
				fmt.Printf("OP_ABILITIES operator=%t member=%t\n", operator, member)
			}
		case *packet.AvailableCommands:
			commands = false
			for _, command := range p.Commands {
				if command.Name == "gamemode" && len(command.Overloads) != 0 {
					commands = true
				}
			}
			if revoked && commands {
				return fmt.Errorf("gamemode still advertised after deop")
			}
			catalog = true
			digest, err := commandCatalog(p)
			if err != nil {
				return err
			}
			if commands {
				if manifest := os.Getenv("SCULITH_OP_CHOICES"); manifest != "" {
					if err := checkRegistryChoices(p, manifest); err != nil {
						return err
					}
				}
				for name, length := range map[string]int{"kill": 1, "gamemode": 2, "give": 3} {
					found := false
					for _, cmd := range p.Commands {
						if cmd.Name == name {
							for _, overload := range cmd.Overloads {
								args := overload.Parameters
								if len(args) >= length && args[length-1].Optional {
									found = true
								}
							}
						}
					}
					if !found {
						return fmt.Errorf("missing follow-up argument for %s", name)
					}
				}
			}
			fmt.Printf("OP_CATALOG commands=%d gamemode=%t signature=%s\n", len(p.Commands), commands, digest)
		case *packet.SetPlayerGameType:
			if revoked {
				if p.GameType == 1 {
					return fmt.Errorf("creative mode granted after deop")
				}
				if p.GameType == 2 && sent && member {
					fmt.Printf("OP_CONNECTED protocol=%d phase=%s forms=%d operator=%t\n", protocol.CurrentProtocol, phase, forms, operator)
					return nil
				}
				continue
			}
			if p.GameType == 1 && sent && !creative {
				creative = true
				fmt.Println("OP_COMMAND_APPLIED")
			} else if p.GameType == 0 && creative {
				if (restart && !member) || (!restart && !operator) {
					return fmt.Errorf("unexpected final operator state on %s", phase)
				}
				fmt.Printf("OP_CONNECTED protocol=%d phase=%s forms=%d operator=%t\n", protocol.CurrentProtocol, phase, forms, operator)
				return nil
			}
		}
		if first && !requested && forms == 4 && member {
			requested = true
			fmt.Println("OP_READY_FOR_GRANT")
		}
		canTest := (!first || requested) && operator && commands
		if !sent && (canTest || (revoked && member && catalog)) {
			sent = true
			line := "/gamemode creative"
			if first {
				line = "/execute as @s at @s run gamemode creative @s"
			}
			if err := c.WritePacket(&packet.CommandRequest{
				CommandLine:   line,
				CommandOrigin: protocol.CommandOrigin{Origin: protocol.CommandOriginPlayer, UUID: uuid.New()},
			}); err != nil {
				return err
			}
			if err := c.Flush(); err != nil {
				return err
			}
			if revoked {
				fmt.Println("OP_MEMBER_COMMAND_SENT")
			}
		}
	}
}
