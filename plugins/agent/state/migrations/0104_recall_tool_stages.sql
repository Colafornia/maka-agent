-- Licensed to the Apache Software Foundation (ASF) under one
-- or more contributor license agreements.  See the NOTICE file
-- distributed with this work for additional information
-- regarding copyright ownership.  The ASF licenses this file
-- to you under the Apache License, Version 2.0 (the
-- "License"); you may not use this file except in compliance
-- with the License.  You may obtain a copy of the License at
--
--     http://www.apache.org/licenses/LICENSE-2.0
--
-- Unless required by applicable law or agreed to in writing,
-- software distributed under the License is distributed on an
-- "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
-- KIND, either express or implied.  See the License for the
-- specific language governing permissions and limitations
-- under the License.

ALTER TABLE agent_recall_messages ADD COLUMN superseded_from_sequence INTEGER
    CHECK(superseded_from_sequence IS NULL OR superseded_from_sequence >= sequence);
ALTER TABLE agent_recall_messages ADD COLUMN superseded_until_sequence INTEGER
    CHECK(superseded_until_sequence IS NULL OR (
        superseded_from_sequence IS NOT NULL
        AND superseded_until_sequence > superseded_from_sequence
    ));
ALTER TABLE agent_recall_messages ADD COLUMN result_stage_rank TEXT;
ALTER TABLE agent_recall_messages ADD COLUMN result_stage_key TEXT
    CHECK((result_stage_key IS NULL) = (result_stage_rank IS NULL));

CREATE INDEX agent_recall_result_stages
    ON agent_recall_messages(namespace_id, result_stage_key, superseded_from_sequence)
    WHERE result_stage_key IS NOT NULL AND superseded_until_sequence IS NULL;

CREATE INDEX agent_recall_trace_rows ON agent_recall_messages(namespace_id, role)
    WHERE (role IN ('"tool_result"', '"tool_call"') OR internal = 1);
