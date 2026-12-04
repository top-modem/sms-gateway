-- The COM port a number was uploaded with, so a SIM moved to another port is uploaded again
-- with the new port. NULL (uploads before this column) takes the SIM's current port.
ALTER TABLE sim_platforms ADD COLUMN com_port TEXT;
