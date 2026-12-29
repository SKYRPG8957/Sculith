package main

import (
	"fmt"
	"strings"
	"testing"

	"github.com/sandertv/gophertunnel/minecraft/protocol"
	"github.com/sandertv/gophertunnel/minecraft/protocol/packet"
)

func TestIntroWireForm(t *testing.T) {
	const page = `{"type":"form","title":"스컬리스 테스트 · %d/3","content":"","elements":[
		{"type":"button","text":"이전","image":null},
		{"type":"button","text":"닫기","image":null},
		{"type":"button","text":"다음","image":null}]}`
	for stage, expected := range []struct{ page, response int }{{1, 2}, {2, 0}, {1, 0}, {3, 1}} {
		reply, err := introResponse([]byte(fmt.Sprintf(page, expected.page)), stage)
		if err != nil || string(reply) != fmt.Sprint(expected.response) {
			t.Fatalf("stage %d: got %q, %v", stage, reply, err)
		}
	}
	first := fmt.Sprintf(page, 1)
	for _, invalid := range []string{
		strings.Replace(first, "elements", "buttons", 1),
		strings.Replace(first, "button", "label", 1),
		strings.Replace(first, "닫기", "다음", 1),
		fmt.Sprintf(page, 3),
	} {
		if _, err := introResponse([]byte(invalid), 0); err == nil {
			t.Errorf("invalid first page accepted: %s", invalid)
		}
	}
}

func TestCommandCatalog(t *testing.T) {
	p := &packet.AvailableCommands{
		Enums:      []protocol.CommandEnum{{Type: "mode", ValueIndices: []uint32{0}}},
		EnumValues: []string{"survival"},
		Commands: []protocol.Command{
			{Name: "gamemode", AliasesOffset: ^uint32(0), Overloads: []protocol.CommandOverload{
				{Parameters: []protocol.CommandParameter{{Name: "mode", Type: protocol.CommandArgValid | protocol.CommandArgEnum}}},
				{},
			}},
			{Name: "list", AliasesOffset: 0},
		},
	}
	want, err := commandCatalog(p)
	if err != nil {
		t.Fatal(err)
	}
	p.Commands[0], p.Commands[1] = p.Commands[1], p.Commands[0]
	overloads := p.Commands[1].Overloads
	overloads[0], overloads[1] = overloads[1], overloads[0]
	if got, err := commandCatalog(p); err != nil || got != want {
		t.Fatalf("reordered commands changed the signature: %s, %v", got, err)
	}
	p.Commands[1].Overloads = overloads[1:]
	if got, err := commandCatalog(p); err != nil || got == want {
		t.Fatalf("missing overload was not detected: %s, %v", got, err)
	}
	overloads[1].Parameters[0].Type++
	if _, err := commandCatalog(p); err == nil {
		t.Fatal("accepted an out-of-range enum")
	}
	overloads[1].Parameters[0].Type--
	p.Enums[0].ValueIndices[0]++
	if _, err := commandCatalog(p); err == nil {
		t.Fatal("accepted an out-of-range enum value")
	}
}

func TestRegistryChoiceUsesParameterTable(t *testing.T) {
	const enum = protocol.CommandArgValid | protocol.CommandArgEnum
	p := &packet.AvailableCommands{
		Enums:      []protocol.CommandEnum{{ValueIndices: []uint32{0, 1}}, {ValueIndices: []uint32{2}}},
		EnumValues: []string{"ice_ball", "minecraft:ice_ball", "arrow"},
		Commands: []protocol.Command{{
			Name: "give", AliasesOffset: ^uint32(0),
			Overloads: []protocol.CommandOverload{
				{Parameters: []protocol.CommandParameter{{Type: enum}, {Type: enum | 1}}},
				{Parameters: []protocol.CommandParameter{{Type: enum}, {Type: protocol.CommandArgValid | 0x38}}},
			},
		}},
	}
	if _, err := commandCatalog(p); err != nil {
		t.Fatal(err)
	}
	const manifest = `{"items":["ice_ball"]}`
	if err := checkRegistryChoices(p, manifest); err == nil {
		t.Fatal("accepted choices from wrong argument")
	}
	p.Enums[1].ValueIndices = []uint32{0}
	if err := checkRegistryChoices(p, manifest); err == nil {
		t.Fatal("accepted only the short name")
	}
	p.Enums[1].ValueIndices = []uint32{0, 1}
	if err := checkRegistryChoices(p, manifest); err != nil {
		t.Fatal(err)
	}
}

func TestExecuteFollowsItsOwnChain(t *testing.T) {
	var p packet.AvailableCommands
	cmd := protocol.Command{Name: "execute", AliasesOffset: ^uint32(0), ChainedSubcommandOffsets: []uint32{0}}
	var table protocol.ChainedSubcommand
	for i, name := range []string{"as", "summon", "run"} {
		id := uint32(i)
		p.ChainedSubcommandValues = append(p.ChainedSubcommandValues, name)
		p.EnumValues = append(p.EnumValues, name)
		p.Enums = append(p.Enums, protocol.CommandEnum{ValueIndices: []uint32{id}})
		table.Values = append(table.Values, protocol.ChainedSubcommandValue{Index: id, Value: id})
		args := []protocol.CommandParameter{{Name: "subcommand", Type: protocol.CommandArgValid | protocol.CommandArgEnum | id}}
		if name == "run" {
			args = append(args, protocol.CommandParameter{Type: protocol.CommandArgValid | 0x5a, Options: protocol.ParamOptionHasSemanticConstraint})
		} else {
			args = append(args, protocol.CommandParameter{Type: protocol.CommandArgValid | 8},
				protocol.CommandParameter{Type: protocol.CommandArgValid | protocol.CommandArgTypeChainedCommand, Options: protocol.ParamOptionAsChainedCommand})
		}
		cmd.Overloads = append(cmd.Overloads, protocol.CommandOverload{Chaining: true, Parameters: args})
	}
	p.ChainedSubcommands = []protocol.ChainedSubcommand{table}
	p.Commands = []protocol.Command{cmd}
	if _, err := commandCatalog(&p); err != nil {
		t.Fatal(err)
	}
	table.Values[2].Value = 0
	if _, err := commandCatalog(&p); err == nil {
		t.Fatal("accepted run pointing at the as enum")
	}
	table.Values[2].Value = 2
	table.Values[2].Index = 3
	if _, err := commandCatalog(&p); err == nil {
		t.Fatal("accepted missing chain label")
	}
	table.Values[2].Index = 2
	cmd.Overloads[1].Parameters[2].Options = 0
	if _, err := commandCatalog(&p); err == nil {
		t.Fatal("accepted summon without a continuation flag")
	}
}
