#![no_std]
use soroban_sdk::{contract, contractimpl, contracttype, Address, Env, String, Symbol};

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Kind {
    Plain,
    Tagged(Symbol),
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Note {
    pub owner: Address,
    pub kind: Kind,
    pub text: String,
    pub count: u32,
}

#[contract]
pub struct Contract;

#[contractimpl]
impl Contract {
    pub fn bump(_env: Env, note: Note, by: u32) -> Note {
        Note {
            count: note.count + by,
            ..note
        }
    }
}
